import { execFile } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http, { type IncomingMessage, type Server } from "node:http";
import os from "node:os";
import path from "node:path";
import type { JsonValue } from "orca/host";
import type { OrcaWorkerApi } from "orca/worker";
import { readInstallerHandoff } from "./handoff";
import type {
  AccountIdentity,
  ApplyUpdateResult,
  AuthFlowState,
  AuthStatus,
  BalanceLevel,
  CompleteCodeResult,
  ModelShare,
  RemoteConfig,
  ServerOverviewResponse,
  ServerSummaryResponse,
  StartAuthResult,
  WalletSummary,
} from "./types";

const PLUGIN_VERSION = "1.0.0";
const PLUGIN_CLIENT_ID = "orca-wallet";
const DEFAULT_API_ORIGIN = "https://www.token-matrix.com";
const SECRET_TOKEN_KEY = "wallet.readToken";
const STORAGE_STATE_KEY = "wallet.cache.v1";
const SNOOZE_MS = 24 * 60 * 60 * 1000;
const AUTH_SESSION_TTL_MS = 5 * 60 * 1000;
const HTTP_TIMEOUT_MS = 12_000;
const SPINNER_FRAMES = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"] as const;

const MODEL_COLORS = [
  "#10b981",
  "#3b82f6",
  "#8b5cf6",
  "#f59e0b",
  "#06b6d4",
  "#ec4899",
  "#84cc16",
  "#14b8a6",
  "#6366f1",
  "#f97316",
] as const;

const SECURITY_HEADERS: Record<string, string> = {
  "content-type": "text/html; charset=utf-8",
  "cache-control": "no-store",
  "referrer-policy": "no-referrer",
  "x-content-type-options": "nosniff",
};

interface CachedState {
  account: AccountIdentity;
  balanceYuan: number;
  todayYuan: number;
  monthYuan: number;
  dailyAvgYuan: number;
  estDays: number;
  models: ModelShare[];
  config: RemoteConfig | null;
  handoffApiOrigin: string | null;
  masked: boolean;
  ignoredUpdateVersion: string | null;
  snoozedUntilMs: number;
  lastOverviewAtMs: number;
  lastAlertLevel: BalanceLevel;
}

interface PendingAuthSession {
  state: string;
  codeVerifier: string;
  codeChallenge: string;
  redirectUri: string;
  authorizeUrl: string;
  consumed: boolean;
  outcome: { ok: boolean; message: string } | null;
  server: Server;
  timer: ReturnType<typeof setTimeout>;
}

const DEFAULT_CACHE: CachedState = {
  account: { nickname: "", maskedEmail: "" },
  balanceYuan: 0,
  todayYuan: 0,
  monthYuan: 0,
  dailyAvgYuan: 0,
  estDays: 0,
  models: [],
  config: null,
  handoffApiOrigin: null,
  masked: false,
  ignoredUpdateVersion: null,
  snoozedUntilMs: 0,
  lastOverviewAtMs: 0,
  lastAlertLevel: "normal",
};

export function defaultRemoteConfig(apiOrigin: string): RemoteConfig {
  const origin = normalizeApiOrigin(apiOrigin);
  return {
    version: "default",
    labels: {
      statusPrefix: "可用",
      balanceTitle: "可用余额",
      rechargeCta: "去充值",
      todayLabel: "今日已用",
      monthLabel: "本月已用",
      modelsTitle: "本月模型分布",
      modelsMoreLabel: "用量明细",
    },
    links: {
      walletUrl: `${origin}/console/wallet`,
      usageUrl: `${origin}/console/usage?tab=detail`,
    },
    models: { enabled: true },
    invite: {
      enabled: true,
      title: "好友充值 返平台红包",
      desc: "邀请好友充值，平台扩容所获算力以平台红包的形式返还。",
      perks: ["好友每笔充值即时返", "消费叠加助你升等级"],
      copyLinkLabel: "复制邀请链接",
      inviteUrl: `${origin}/console/wallet?p=invite`,
    },
    policy: {
      summaryPollSec: 300,
      overviewCacheSec: 300,
      lowBalanceYuan: 10,
      criticalBalanceYuan: 1,
    },
    update: null,
  };
}

export function normalizeApiOrigin(raw: unknown): string {
  if (typeof raw !== "string" || !raw.trim()) return DEFAULT_API_ORIGIN;
  try {
    const parsed = new URL(raw.trim());
    const isHttps = parsed.protocol === "https:";
    const isLocal =
      parsed.protocol === "http:" &&
      (parsed.hostname === "127.0.0.1" || parsed.hostname === "localhost");
    if (!isHttps && !isLocal) return DEFAULT_API_ORIGIN;
    return `${parsed.protocol}//${parsed.host}`;
  } catch {
    return DEFAULT_API_ORIGIN;
  }
}

export function isAllowedExternalUrl(rawUrl: string, apiOrigin = DEFAULT_API_ORIGIN): boolean {
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    return false;
  }
  if (
    parsed.protocol === "https:" &&
    (parsed.hostname === "www.token-matrix.com" || parsed.hostname === "token-matrix.com")
  ) {
    return true;
  }
  try {
    const configured = new URL(normalizeApiOrigin(apiOrigin));
    if (parsed.origin === configured.origin) {
      return true;
    }
  } catch {
    // ignore
  }
  return false;
}

function safeAllowedUrl(raw: unknown, fallback: string, apiOrigin: string): string {
  if (typeof raw === "string" && raw.trim() && isAllowedExternalUrl(raw.trim(), apiOrigin)) {
    return raw.trim();
  }
  return fallback;
}

function nonEmptyString(raw: unknown, fallback: string, maxLen = 140): string {
  return typeof raw === "string" && raw.trim() ? raw.trim().slice(0, maxLen) : fallback;
}

function clampFinite(raw: unknown, fallback: number, min: number, max: number): number {
  const n = Number(raw);
  return Number.isFinite(n) ? Math.max(min, Math.min(max, n)) : fallback;
}

// Deep-merges partial server config with safe defaults and enforces the URL allowlist
// before any link can reach `<a href>` or the clipboard.
export function normalizeRemoteConfig(raw: unknown, apiOrigin: string): RemoteConfig {
  const base = defaultRemoteConfig(apiOrigin);
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return base;
  }
  const obj = raw as Partial<RemoteConfig>;
  const labels = (obj.labels && typeof obj.labels === "object" ? obj.labels : {}) as Partial<RemoteConfig["labels"]>;
  const links = (obj.links && typeof obj.links === "object" ? obj.links : {}) as Partial<RemoteConfig["links"]>;
  const models = (obj.models && typeof obj.models === "object" ? obj.models : {}) as Partial<RemoteConfig["models"]>;
  const invite = (obj.invite && typeof obj.invite === "object" ? obj.invite : {}) as Partial<RemoteConfig["invite"]>;
  const policy = (obj.policy && typeof obj.policy === "object" ? obj.policy : {}) as Partial<RemoteConfig["policy"]>;

  const perks =
    Array.isArray(invite.perks) && invite.perks.length > 0
      ? invite.perks
          .filter((p): p is string => typeof p === "string" && p.trim().length > 0)
          .map((p) => p.trim().slice(0, 64))
          .slice(0, 4)
      : base.invite.perks;

  let update: RemoteConfig["update"] = null;
  if (obj.update && typeof obj.update === "object" && typeof obj.update.version === "string" && obj.update.version.trim()) {
    const dl =
      typeof obj.update.downloadUrl === "string" && isAllowedExternalUrl(obj.update.downloadUrl.trim(), apiOrigin)
        ? obj.update.downloadUrl.trim()
        : undefined;
    update = {
      version: obj.update.version.trim().slice(0, 32),
      summary: nonEmptyString(obj.update.summary, "优化性能与稳定性", 140),
      ...(dl ? { downloadUrl: dl } : {}),
    };
  }

  return {
    version: nonEmptyString(obj.version, base.version, 48),
    labels: {
      statusPrefix: nonEmptyString(labels.statusPrefix, base.labels.statusPrefix, 16),
      balanceTitle: nonEmptyString(labels.balanceTitle, base.labels.balanceTitle, 24),
      rechargeCta: nonEmptyString(labels.rechargeCta, base.labels.rechargeCta, 16),
      todayLabel: nonEmptyString(labels.todayLabel, base.labels.todayLabel, 20),
      monthLabel: nonEmptyString(labels.monthLabel, base.labels.monthLabel, 20),
      modelsTitle: nonEmptyString(labels.modelsTitle, base.labels.modelsTitle, 24),
      modelsMoreLabel: nonEmptyString(labels.modelsMoreLabel, base.labels.modelsMoreLabel, 16),
    },
    links: {
      walletUrl: safeAllowedUrl(links.walletUrl, base.links.walletUrl, apiOrigin),
      usageUrl: safeAllowedUrl(links.usageUrl, base.links.usageUrl, apiOrigin),
    },
    models: {
      enabled: models.enabled !== false,
    },
    invite: {
      enabled: invite.enabled !== false,
      title: nonEmptyString(invite.title, base.invite.title, 40),
      desc: nonEmptyString(invite.desc, base.invite.desc, 140),
      perks: perks.length > 0 ? perks : base.invite.perks,
      copyLinkLabel: nonEmptyString(invite.copyLinkLabel, base.invite.copyLinkLabel, 24),
      inviteUrl: safeAllowedUrl(invite.inviteUrl, base.invite.inviteUrl, apiOrigin),
    },
    policy: {
      summaryPollSec: Math.round(clampFinite(policy.summaryPollSec, base.policy.summaryPollSec, 60, 3600)),
      overviewCacheSec: Math.round(clampFinite(policy.overviewCacheSec, base.policy.overviewCacheSec, 30, 3600)),
      lowBalanceYuan: clampFinite(policy.lowBalanceYuan, base.policy.lowBalanceYuan, 0, 100_000),
      criticalBalanceYuan: clampFinite(policy.criticalBalanceYuan, base.policy.criticalBalanceYuan, 0, 100_000),
    },
    update,
  };
}

export function maskEmail(email: string): string {
  const trimmed = email.trim();
  const at = trimmed.indexOf("@");
  if (at <= 0) return trimmed;
  const local = trimmed.slice(0, at);
  const domain = trimmed.slice(at + 1);
  if (local.includes("*")) return `${local}@${domain}`;
  const prefix = local.slice(0, Math.min(2, local.length));
  return `${prefix}***@${domain}`;
}

export function formatAccountLabel(nickname: string, maskedEmail: string): string {
  const name = nickname.trim();
  const email = maskEmail(maskedEmail);
  if (name && email) return `${name}（${email}）`;
  return name || email;
}

export function formatStatusBalance(yuan: number): string {
  const safe = Math.max(0, yuan);
  if (safe >= 10) return `¥${Math.floor(safe)}`;
  return `¥${safe.toFixed(2)}`;
}

export function resolveBalanceLevel(
  balanceYuan: number,
  policy: RemoteConfig["policy"],
): BalanceLevel {
  if (balanceYuan < policy.criticalBalanceYuan) return "critical";
  if (balanceYuan < policy.lowBalanceYuan) return "low";
  return "normal";
}

export function isNewerSemver(remote: string, current: string): boolean {
  const parse = (v: string) =>
    v
      .replace(/^v/i, "")
      .split(".")
      .slice(0, 3)
      .map((n) => Number.parseInt(n, 10) || 0);
  const r = parse(remote);
  const c = parse(current);
  for (let i = 0; i < 3; i++) {
    if ((r[i] ?? 0) > (c[i] ?? 0)) return true;
    if ((r[i] ?? 0) < (c[i] ?? 0)) return false;
  }
  return false;
}

function resolveTimezone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "Asia/Shanghai";
  } catch {
    return "Asia/Shanghai";
  }
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function renderLoopbackDoneHtml(ok: boolean, message: string, apiOrigin: string): string {
  const safeMsg = escapeHtml(message);
  const safeOrigin = escapeHtml(normalizeApiOrigin(apiOrigin));
  return `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width,initial-scale=1" />
  <meta name="referrer" content="no-referrer" />
  <title>${ok ? "授权成功" : "授权失败"} · Token Matrix</title>
  <style>
    * { box-sizing: border-box; }
    html, body { height: 100%; margin: 0; }
    body {
      min-height: 100dvh;
      display: flex;
      flex-direction: column;
      background: linear-gradient(180deg, #fcfdfc 0%, #f8faf9 100%);
      color: #111111;
      font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", "Helvetica Neue", sans-serif;
      -webkit-font-smoothing: antialiased;
      position: relative;
    }
    body::before {
      content: "";
      position: fixed;
      inset: 0;
      z-index: 0;
      pointer-events: none;
      background-image: radial-gradient(circle, rgba(17, 17, 17, 0.105) 1.15px, transparent 1.15px);
      background-size: 22px 22px;
      opacity: 0.85;
    }
    .c-header {
      position: sticky;
      top: 0;
      z-index: 10;
      border-bottom: 1px dashed rgba(17, 17, 17, 0.09);
      background: rgba(252, 253, 252, 0.86);
      backdrop-filter: blur(12px);
    }
    .c-header-inner {
      width: 100%;
      max-width: 1440px;
      height: 76px;
      margin: 0 auto;
      padding: 0 32px;
      display: flex;
      align-items: center;
    }
    .c-brand {
      display: inline-flex;
      align-items: center;
      gap: 10px;
      text-decoration: none;
    }
    .c-bezel {
      width: 32px;
      height: 32px;
      border-radius: 9px;
      background: radial-gradient(circle at 78% 18%, #1e6b43 0%, #0d3a23 42%, #06180f 100%);
      box-shadow: 0 2px 6px rgba(3, 23, 14, 0.16), inset 0 1px 0 rgba(255, 255, 255, 0.18);
      display: inline-flex;
      align-items: center;
      justify-content: center;
    }
    .c-wordmark {
      font-size: 20px;
      font-weight: 700;
      letter-spacing: -0.036em;
      background: linear-gradient(102deg, #03170e 0%, #08482c 30%, #088f4c 58%, #07c160 80%, #44e391 100%);
      -webkit-background-clip: text;
      background-clip: text;
      color: transparent;
    }
    .stage {
      position: relative;
      z-index: 1;
      flex: 1;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 32px 24px 72px;
      text-align: center;
    }
    .ico {
      width: 44px;
      height: 44px;
      border-radius: 50%;
      margin: 0 auto 16px;
      display: inline-flex;
      align-items: center;
      justify-content: center;
      font-size: 20px;
      font-weight: 700;
      background: ${ok ? "rgba(7, 193, 96, 0.12)" : "rgba(239, 68, 68, 0.12)"};
      color: ${ok ? "#059669" : "#dc2626"};
    }
    h1 { margin: 0 0 8px; font-size: 22px; font-weight: 700; letter-spacing: -0.02em; }
    p { margin: 0; font-size: 14px; color: #6b7280; }
  </style>
</head>
<body>
  <header class="c-header">
    <div class="c-header-inner">
      <a class="c-brand" href="${safeOrigin}/" target="_blank" rel="noreferrer">
        <span class="c-bezel" aria-hidden="true">
          <svg width="16" height="16" viewBox="0 0 18 18" fill="none">
            <circle cx="5.2" cy="5.2" r="2.1" fill="#3de08c" />
            <circle cx="12.8" cy="5.2" r="2.1" fill="#e6faef" fill-opacity="0.92" />
            <circle cx="5.2" cy="12.8" r="2.1" fill="#e6faef" fill-opacity="0.92" />
            <circle cx="12.8" cy="12.8" r="2.1" fill="#07c160" />
          </svg>
        </span>
        <span class="c-wordmark">Token Matrix</span>
      </a>
    </div>
  </header>
  <main class="stage">
    <section>
      <div class="ico">${ok ? "✓" : "!"}</div>
      <h1>${ok ? "授权成功" : "授权未能完成"}</h1>
      <p>${safeMsg}</p>
    </section>
  </main>
</body>
</html>`;
}

function readRequestBody(req: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    const decoder = new TextDecoder();
    const chunks: string[] = [];
    let total = 0;
    req.on("data", (chunk: string | Uint8Array) => {
      const piece = typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true });
      total += piece.length;
      if (total > 8192) {
        reject(new Error("payload_too_large"));
        return;
      }
      chunks.push(piece);
    });
    req.on("end", () => {
      chunks.push(decoder.decode());
      resolve(chunks.join(""));
    });
    req.on("error", reject);
  });
}

function colorForModel(family: string, index: number): string {
  const f = family.toLowerCase();
  if (f === "claude" && index === 0) return "#10b981";
  if (f === "gpt" && index <= 1) return "#3b82f6";
  if (f === "gemini" && index <= 3) return "#f59e0b";
  return MODEL_COLORS[index % MODEL_COLORS.length]!;
}

function asRecord(input: JsonValue | undefined): Record<string, JsonValue> {
  if (input && typeof input === "object" && !Array.isArray(input)) {
    return input as Record<string, JsonValue>;
  }
  return {};
}

function asString(v: JsonValue | undefined): string {
  return typeof v === "string" ? v : "";
}

function shouldShowUpdate(cache: CachedState, config: RemoteConfig, authStatus: AuthStatus, nowMs: number): boolean {
  const upd = config.update;
  if (!upd || authStatus !== "signed_in") return false;
  if (!isNewerSemver(upd.version, PLUGIN_VERSION)) return false;
  if (cache.ignoredUpdateVersion === upd.version) return false;
  if (cache.snoozedUntilMs > nowMs) return false;
  return true;
}

let activeAuthSession: PendingAuthSession | null = null;
let pollTimer: ReturnType<typeof setTimeout> | null = null;
let activeSpinTimer: ReturnType<typeof setInterval> | null = null;
const activeControllers = new Set<AbortController>();

function stopSpinner(): void {
  if (activeSpinTimer) {
    clearInterval(activeSpinTimer);
    activeSpinTimer = null;
  }
}

function abortActiveRequests(): void {
  for (const ctrl of activeControllers) {
    try {
      ctrl.abort();
    } catch {
      // ignore abort errors
    }
  }
  activeControllers.clear();
}

function teardownPendingAuth(): void {
  if (!activeAuthSession) return;
  clearTimeout(activeAuthSession.timer);
  try {
    activeAuthSession.server.close();
  } catch {
    // ignore close errors
  }
  activeAuthSession = null;
}

function stopPolling(): void {
  if (pollTimer) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
}

export function deactivate(): void {
  stopPolling();
  stopSpinner();
  abortActiveRequests();
  teardownPendingAuth();
}

function resolveLocalOrcaCli(): { command: string; prefixArgs: string[] } | null {
  const plat = os.platform();
  const home = os.homedir();
  const candidates: string[] = [];

  if (plat === "darwin") {
    candidates.push(
      "/Applications/Orca.app/Contents/Resources/bin/orca",
      path.join(home, "Applications", "Orca.app", "Contents", "Resources", "bin", "orca"),
      "/opt/homebrew/bin/orca",
      "/usr/local/bin/orca",
      path.join(home, ".local", "bin", "orca"),
    );
  } else if (plat === "win32") {
    const lad = process.env.LOCALAPPDATA || path.join(home, "AppData", "Local");
    const pf = process.env.ProgramFiles || "C:\\Program Files";
    candidates.push(
      path.join(lad, "Programs", "Orca", "resources", "bin", "orca.exe"),
      path.join(lad, "Programs", "Orca", "resources", "bin", "orca.cmd"),
      path.join(lad, "Orca", "resources", "bin", "orca.exe"),
      path.join(pf, "Orca", "resources", "bin", "orca.exe"),
      path.join(pf, "Orca", "resources", "bin", "orca.cmd"),
      path.join(home, ".local", "bin", "orca.exe"),
    );
  } else {
    candidates.push(path.join(home, ".local", "bin", "orca"), "/usr/local/bin/orca");
  }

  for (const cand of candidates) {
    if (fs.existsSync(cand)) {
      if (plat === "win32" && cand.toLowerCase().endsWith(".cmd")) {
        return { command: process.env.ComSpec || "cmd.exe", prefixArgs: ["/d", "/s", "/c", cand] };
      }
      return { command: cand, prefixArgs: [] };
    }
  }
  return null;
}

function runOrcaCliJson(args: readonly string[]): Promise<{ ok: boolean; stdout: string }> {
  const cli = resolveLocalOrcaCli();
  if (!cli) return Promise.resolve({ ok: false, stdout: "" });
  return new Promise((resolve) => {
    execFile(
      cli.command,
      [...cli.prefixArgs, ...args],
      { timeout: 25_000, windowsHide: true },
      (err, stdout) => {
        resolve({ ok: !err, stdout: stdout || "" });
      },
    );
  });
}

export default async function activate(orca: OrcaWorkerApi): Promise<void> {
  const saved = await orca.storage.get(STORAGE_STATE_KEY);
  const parsed =
    saved && typeof saved === "object" && !Array.isArray(saved)
      ? (saved as Partial<CachedState>)
      : {};
  let cache: CachedState = {
    ...DEFAULT_CACHE,
    ...parsed,
    account: {
      ...DEFAULT_CACHE.account,
      ...(parsed.account ?? {}),
    },
    models: Array.isArray(parsed.models) ? parsed.models : [],
  };

  const readEffectiveApiOrigin = async (): Promise<string> => {
    const configured = await orca.settings.get("apiOrigin");
    const normalizedSetting = normalizeApiOrigin(configured);
    if (normalizedSetting !== DEFAULT_API_ORIGIN) {
      return normalizedSetting;
    }
    return cache.handoffApiOrigin ? normalizeApiOrigin(cache.handoffApiOrigin) : DEFAULT_API_ORIGIN;
  };

  let apiOrigin = await readEffectiveApiOrigin();
  let accessToken = (await orca.secrets.get(SECRET_TOKEN_KEY))?.trim() || null;

  // Claim one-time read-only token handed off by `matrix-setup` after installing Orca.
  // Only delete the handoff file AFTER OS keychain storage (`orca.secrets.set`) succeeds.
  if (!accessToken) {
    const handoff = readInstallerHandoff();
    if (handoff) {
      try {
        await orca.secrets.set(SECRET_TOKEN_KEY, handoff.payload.accessToken);
        handoff.cleanup();
        accessToken = handoff.payload.accessToken;
        if (handoff.payload.apiOrigin) {
          const normalizedHandoffOrigin = normalizeApiOrigin(handoff.payload.apiOrigin);
          cache = { ...cache, handoffApiOrigin: normalizedHandoffOrigin };
          apiOrigin = await readEffectiveApiOrigin();
          await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);
        }
      } catch (err) {
        orca.log(`failed to store installer handoff secret: ${(err as Error).message}`);
      }
    }
  }

  let summaryEtag: string | null = null;
  let overviewEtag: string | null = null;
  let refreshing = false;
  let updatingPlugin = false;
  let manualCodeInFlight = false;
  let lastError: string | null = null;
  let inflightOverview: { force: boolean; promise: Promise<WalletSummary> } | null = null;

  const currentAuthStatus = (): AuthStatus => (accessToken ? "signed_in" : "signed_out");
  const currentAuthFlow = (): AuthFlowState =>
    activeAuthSession && !activeAuthSession.consumed ? "waiting" : "idle";
  const currentAuthUrl = (): string | null =>
    activeAuthSession && !activeAuthSession.consumed ? activeAuthSession.authorizeUrl : null;
  const currentConfig = (): RemoteConfig =>
    cache.config ? normalizeRemoteConfig(cache.config, apiOrigin) : defaultRemoteConfig(apiOrigin);

  const buildSummary = (): WalletSummary => {
    const authStatus = currentAuthStatus();
    const config = currentConfig();
    const level = resolveBalanceLevel(cache.balanceYuan, config.policy);
    return {
      pluginVersion: PLUGIN_VERSION,
      apiOrigin,
      authStatus,
      authFlow: authStatus === "signed_out" ? currentAuthFlow() : "idle",
      authUrl: authStatus === "signed_out" ? currentAuthUrl() : null,
      account: {
        nickname: cache.account.nickname,
        maskedEmail: maskEmail(cache.account.maskedEmail),
      },
      balanceYuan: Number(cache.balanceYuan.toFixed(2)),
      todayYuan: Number(cache.todayYuan.toFixed(2)),
      monthYuan: Number(cache.monthYuan.toFixed(2)),
      dailyAvgYuan: Number(cache.dailyAvgYuan.toFixed(2)),
      estDays: cache.estDays,
      level,
      models: cache.models.slice(),
      config,
      masked: cache.masked,
      refreshing,
      updatingPlugin,
      updateVisible: shouldShowUpdate(cache, config, authStatus, Date.now()),
      lastError,
    };
  };

  const syncStatusBar = async (summary: WalletSummary, refreshGlyph = "↻"): Promise<void> => {
    const prefix = summary.config.labels.statusPrefix || "可用";

    if (summary.authStatus !== "signed_in") {
      await orca.host.call("statusBar.update", {
        id: "tm-balance",
        text: "⠶ 未登录",
        tooltip: "Token Matrix 钱包",
        tone: "neutral",
        visible: true,
      });
      await orca.host.call("statusBar.update", {
        id: "tm-refresh",
        visible: false,
      });
      return;
    }

    const tone = summary.masked
      ? "neutral"
      : summary.level === "critical"
        ? "danger"
        : summary.level === "low"
          ? "warning"
          : "neutral";

    await orca.host.call("statusBar.update", {
      id: "tm-balance",
      text: summary.masked
        ? `⠶ ${prefix} ****`
        : `⠶ ${prefix} ${formatStatusBalance(summary.balanceYuan)}`,
      tooltip: "Token Matrix 钱包",
      tone,
      visible: true,
    });

    await orca.host.call("statusBar.update", {
      id: "tm-refresh",
      text: refreshGlyph,
      tooltip: summary.refreshing ? "正在刷新余额…" : "刷新",
      tone: "neutral",
      visible: true,
    });
  };

  const emitCurrent = async (persist = false): Promise<WalletSummary> => {
    if (persist) {
      await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);
    }
    const summary = buildSummary();
    await syncStatusBar(summary);
    orca.panels.post("wallet:update", summary as unknown as JsonValue);
    return summary;
  };

  const maybeNotifyBalanceThreshold = async (nextLevel: BalanceLevel, balanceYuan: number): Promise<void> => {
    if (nextLevel === cache.lastAlertLevel) return;
    const prev = cache.lastAlertLevel;
    cache = { ...cache, lastAlertLevel: nextLevel };
    if (nextLevel === "critical" && prev !== "critical") {
      await orca.host
        .call("notifications.show", {
          title: "Token Matrix 余额不足",
          body: `当前可用余额仅剩 ¥${balanceYuan.toFixed(2)}，请及时前往官网充值。`,
        })
        .catch(() => {});
    } else if (nextLevel === "low" && prev === "normal") {
      await orca.host
        .call("notifications.show", {
          title: "Token Matrix 余额偏低",
          body: `当前可用余额 ¥${balanceYuan.toFixed(2)}，建议提前补充额度。`,
        })
        .catch(() => {});
    }
  };

  const clearAuthLocal = async (errorNotice: string | null = null): Promise<WalletSummary> => {
    stopPolling();
    stopSpinner();
    teardownPendingAuth();
    refreshing = false;
    accessToken = null;
    summaryEtag = null;
    overviewEtag = null;
    lastError = errorNotice;
    await orca.secrets.delete(SECRET_TOKEN_KEY).catch(() => {});
    cache = {
      ...DEFAULT_CACHE,
      handoffApiOrigin: cache.handoffApiOrigin,
      masked: cache.masked,
      ignoredUpdateVersion: cache.ignoredUpdateVersion,
      snoozedUntilMs: cache.snoozedUntilMs,
    };
    return emitCurrent(true);
  };

  const scheduleNextPoll = (): void => {
    stopPolling();
    if (!accessToken) return;
    const sec = Math.max(60, Math.min(3600, currentConfig().policy.summaryPollSec || 300));
    pollTimer = setTimeout(() => {
      void fetchSummaryRemote(false).finally(() => {
        if (accessToken) scheduleNextPoll();
      });
    }, sec * 1000);
  };

  const fetchJsonWithTimeout = async (
    url: string,
    init: RequestInit,
  ): Promise<Response> => {
    const controller = new AbortController();
    activeControllers.add(controller);
    const timer = setTimeout(() => controller.abort(), HTTP_TIMEOUT_MS);
    try {
      return await fetch(url, { ...init, signal: controller.signal });
    } finally {
      clearTimeout(timer);
      activeControllers.delete(controller);
    }
  };

  const fetchSummaryRemote = async (forceRefresh: boolean): Promise<WalletSummary> => {
    if (!accessToken) return buildSummary();
    const tz = encodeURIComponent(resolveTimezone());
    const url = `${apiOrigin}/api/plugin/wallet/summary?timezone=${tz}${forceRefresh ? "&refresh=1" : ""}`;
    const headers: Record<string, string> = {
      authorization: `Bearer ${accessToken}`,
      accept: "application/json",
    };
    if (!forceRefresh && summaryEtag) {
      headers["if-none-match"] = summaryEtag;
    }

    try {
      const res = await fetchJsonWithTimeout(url, { method: "GET", headers });
      if (res.status === 401 || res.status === 403) {
        return clearAuthLocal("登录已失效，请重新授权");
      }
      if (res.status === 304) {
        lastError = null;
        return buildSummary();
      }
      if (!res.ok) {
        return buildSummary();
      }
      const nextEtag = res.headers.get("etag");
      if (nextEtag) summaryEtag = nextEtag;
      const data = (await res.json()) as ServerSummaryResponse;
      const cfg = currentConfig();
      const nextPolicy = {
        ...cfg.policy,
        summaryPollSec: Math.max(60, Math.min(3600, Number(data.pollSec) || cfg.policy.summaryPollSec)),
      };
      const nextLevel = resolveBalanceLevel(Number(data.balanceYuan) || 0, nextPolicy);
      cache = {
        ...cache,
        balanceYuan: Number(data.balanceYuan) || 0,
        todayYuan: Number(data.todayYuan) || 0,
        config: {
          ...cfg,
          labels: {
            ...cfg.labels,
            statusPrefix: data.statusPrefix || cfg.labels.statusPrefix,
          },
          policy: nextPolicy,
        },
      };
      lastError = null;
      await maybeNotifyBalanceThreshold(nextLevel, cache.balanceYuan);
      return emitCurrent(true);
    } catch {
      // Keep last cached balance on transient network hiccups.
      return buildSummary();
    }
  };

  const fetchOverviewRemote = async (forceRefresh: boolean): Promise<WalletSummary> => {
    if (!accessToken) return buildSummary();
    if (inflightOverview) {
      if (!forceRefresh || inflightOverview.force) {
        return inflightOverview.promise;
      }
      await inflightOverview.promise.catch(() => {});
      if (!accessToken) return buildSummary();
    }

    const tokenAtStart = accessToken;
    const promise = (async (): Promise<WalletSummary> => {
      refreshing = true;
      const pendingSummary = buildSummary();
      orca.panels.post("wallet:update", pendingSummary as unknown as JsonValue);

      let frameIdx = 0;
      await syncStatusBar(pendingSummary, SPINNER_FRAMES[0]);
      stopSpinner();
      activeSpinTimer = setInterval(() => {
        if (!accessToken || !refreshing) {
          stopSpinner();
          return;
        }
        frameIdx = (frameIdx + 1) % SPINNER_FRAMES.length;
        void orca.host.call("statusBar.update", {
          id: "tm-refresh",
          text: SPINNER_FRAMES[frameIdx],
          tooltip: "正在刷新余额…",
          tone: "neutral",
          visible: true,
        });
      }, 85);

      let signedOutDuringFetch = false;
      try {
        const tz = encodeURIComponent(resolveTimezone());
        const url = `${apiOrigin}/api/plugin/wallet/overview?timezone=${tz}${forceRefresh ? "&refresh=1" : ""}`;
        const headers: Record<string, string> = {
          authorization: `Bearer ${tokenAtStart}`,
          accept: "application/json",
        };
        if (!forceRefresh && overviewEtag) {
          headers["if-none-match"] = overviewEtag;
        }

        const res = await fetchJsonWithTimeout(url, { method: "GET", headers });
        if (accessToken !== tokenAtStart) {
          signedOutDuringFetch = true;
          return buildSummary();
        }
        if (res.status === 401 || res.status === 403) {
          signedOutDuringFetch = true;
          return clearAuthLocal("登录已失效，请重新授权");
        }
        if (res.status === 304) {
          cache = { ...cache, lastOverviewAtMs: Date.now() };
          lastError = null;
        } else if (!res.ok) {
          lastError = `同步失败 (${res.status})，当前展示缓存数据`;
        } else {
          const nextEtag = res.headers.get("etag");
          if (nextEtag) overviewEtag = nextEtag;

          const data = (await res.json()) as ServerOverviewResponse;
          const models: ModelShare[] = Array.isArray(data.models)
            ? data.models.map((m, idx) => ({
                id: String(m.id || ""),
                name: String(m.name || m.id || ""),
                family: String(m.family || ""),
                spentYuan: Number(m.spentYuan) || 0,
                sharePct: Math.max(0, Math.min(100, Math.round(Number(m.sharePct) || 0))),
                color: colorForModel(String(m.family || ""), idx),
              }))
            : [];

          const nextConfig = normalizeRemoteConfig(data.config, apiOrigin);
          const nextLevel = resolveBalanceLevel(Number(data.balanceYuan) || 0, nextConfig.policy);

          cache = {
            ...cache,
            account: {
              nickname: data.account?.nickname || "",
              maskedEmail: maskEmail(data.account?.maskedEmail || ""),
            },
            balanceYuan: Number(data.balanceYuan) || 0,
            todayYuan: Number(data.todayYuan) || 0,
            monthYuan: Number(data.monthYuan) || 0,
            dailyAvgYuan: Number(data.dailyAvgYuan) || 0,
            estDays: Math.max(0, Math.floor(Number(data.estDays) || 0)),
            models,
            config: nextConfig,
            lastOverviewAtMs: Date.now(),
          };
          lastError = null;
          await maybeNotifyBalanceThreshold(nextLevel, cache.balanceYuan);
          scheduleNextPoll();
        }
      } catch {
        if (accessToken === tokenAtStart) {
          lastError = "网络异常，当前展示上次同步数据";
        }
      } finally {
        stopSpinner();
        refreshing = false;
      }

      return signedOutDuringFetch ? buildSummary() : emitCurrent(true);
    })();

    const slot = { force: forceRefresh, promise };
    inflightOverview = slot;
    try {
      return await promise;
    } finally {
      if (inflightOverview === slot) {
        inflightOverview = null;
      }
    }
  };

  const exchangeCodeForToken = async (
    code: string,
    codeVerifier: string,
    redirectUri?: string,
  ): Promise<{ ok: true } | { ok: false; error: string }> => {
    const deviceLabel = `${os.platform()}-${os.arch()}`;
    try {
      const res = await fetchJsonWithTimeout(`${apiOrigin}/api/plugin/oauth/token`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json",
        },
        body: JSON.stringify({
          grantType: "authorization_code",
          clientId: PLUGIN_CLIENT_ID,
          code,
          codeVerifier,
          redirectUri,
          deviceLabel,
        }),
      });
      const body = (await res.json().catch(() => ({}))) as {
        accessToken?: string;
        message?: string;
      };
      if (!res.ok || typeof body.accessToken !== "string" || !body.accessToken.startsWith("tmo_")) {
        return { ok: false, error: body.message || "授权码无效或已过期，请重新登录" };
      }
      await orca.secrets.set(SECRET_TOKEN_KEY, body.accessToken);
      accessToken = body.accessToken;
      summaryEtag = null;
      overviewEtag = null;
      lastError = null;
      await fetchOverviewRemote(true);
      scheduleNextPoll();
      return { ok: true };
    } catch {
      return { ok: false, error: "连接官网校验授权码失败，请检查网络后重试" };
    }
  };

  const startBrowserAuth = async (): Promise<StartAuthResult> => {
    teardownPendingAuth();
    apiOrigin = await readEffectiveApiOrigin();

    const authState = crypto.randomBytes(16).toString("hex");
    const codeVerifier = crypto.randomBytes(32).toString("base64url");
    const codeChallenge = crypto.createHash("sha256").update(codeVerifier).digest("base64url");

    let redirectUri = "";
    const server = http.createServer((req, res) => {
      const reqUrl = new URL(req.url || "/", "http://127.0.0.1");
      const method = (req.method || "GET").toUpperCase();

      if (method === "POST" && reqUrl.pathname === "/oauth-callback") {
        void readRequestBody(req)
          .then(async (rawBody) => {
            const params = new URLSearchParams(rawBody);
            const incomingState = params.get("state") || "";
            const incomingCode = params.get("code") || "";

            if (
              !activeAuthSession ||
              activeAuthSession.consumed ||
              incomingState !== authState ||
              !incomingCode
            ) {
              res.writeHead(400, SECURITY_HEADERS);
              res.end(
                renderLoopbackDoneHtml(
                  false,
                  "授权状态校验失败或已过期，请返回 Orca 重新发起登录。",
                  apiOrigin,
                ),
              );
              return;
            }

            const sessionRef = activeAuthSession;
            sessionRef.consumed = true;
            const exchanged = await exchangeCodeForToken(incomingCode, codeVerifier, redirectUri);
            sessionRef.outcome = exchanged.ok
              ? { ok: true, message: "Orca 钱包插件已自动登录，可以关闭此页面并返回 Orca。" }
              : { ok: false, message: exchanged.error };

            if (!exchanged.ok) {
              lastError = exchanged.error;
              await emitCurrent(false);
            }

            clearTimeout(sessionRef.timer);
            sessionRef.timer = setTimeout(() => {
              if (activeAuthSession === sessionRef) {
                teardownPendingAuth();
                if (!accessToken) void emitCurrent(false);
              }
            }, 15_000);

            res.writeHead(303, {
              location: "/oauth-callback",
              "cache-control": "no-store",
              "referrer-policy": "no-referrer",
            });
            res.end();
          })
          .catch(() => {
            res.writeHead(400, SECURITY_HEADERS);
            res.end(renderLoopbackDoneHtml(false, "授权请求异常，请返回 Orca 重试。", apiOrigin));
          });
        return;
      }

      if (method === "GET" && reqUrl.pathname === "/oauth-callback") {
        const outcome = activeAuthSession?.outcome ?? null;
        if (!outcome) {
          res.writeHead(400, SECURITY_HEADERS);
          res.end(
            renderLoopbackDoneHtml(
              false,
              "授权会话不存在或已过期，请返回 Orca 重新发起登录。",
              apiOrigin,
            ),
          );
          return;
        }
        res.writeHead(200, { ...SECURITY_HEADERS, connection: "close" });
        res.end(renderLoopbackDoneHtml(outcome.ok, outcome.message, apiOrigin));
        return;
      }

      res.writeHead(404, { "content-type": "text/plain; charset=utf-8" });
      res.end("Not Found");
    });

    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => {
        server.off("error", reject);
        resolve();
      });
    });

    const address = server.address();
    if (!address || typeof address === "string") {
      server.close();
      return { ok: false, error: "本地回跳监听启动失败" };
    }

    redirectUri = `http://127.0.0.1:${address.port}/oauth-callback`;
    const authParams = new URLSearchParams({
      client_id: PLUGIN_CLIENT_ID,
      code_challenge: codeChallenge,
      code_challenge_method: "S256",
      redirect_uri: redirectUri,
      state: authState,
    });
    const authorizeUrl = `${apiOrigin}/auth/plugin-authorize?${authParams.toString()}`;

    const timer = setTimeout(() => {
      teardownPendingAuth();
      void emitCurrent(false);
    }, AUTH_SESSION_TTL_MS);

    activeAuthSession = {
      state: authState,
      codeVerifier,
      codeChallenge,
      redirectUri,
      authorizeUrl,
      consumed: false,
      outcome: null,
      server,
      timer,
    };

    await emitCurrent(false);
    return { ok: true, authorizeUrl };
  };

  const signOut = async (): Promise<WalletSummary> => {
    const tokenToRevoke = accessToken;
    await clearAuthLocal(null);
    if (tokenToRevoke) {
      await fetchJsonWithTimeout(`${apiOrigin}/api/plugin/oauth/revoke`, {
        method: "POST",
        headers: { authorization: `Bearer ${tokenToRevoke}` },
      }).catch(() => {});
    }
    return buildSummary();
  };

  const applyPluginUpdate = async (): Promise<ApplyUpdateResult> => {
    const upd = currentConfig().update;
    if (!upd || updatingPlugin) {
      return { ok: false, message: "当前已是最新版本" };
    }
    updatingPlugin = true;
    orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);
    try {
      // Discover our installed pluginKey first so we only update this plugin (never `--all`).
      let targetKey: string | null = null;
      const listRes = await runOrcaCliJson(["plugin", "list", "--json"]);
      if (listRes.ok && listRes.stdout) {
        try {
          const parsed = JSON.parse(listRes.stdout) as {
            result?: { plugins?: Array<{ pluginKey?: string; isDev?: boolean }> };
          };
          const match = parsed.result?.plugins?.find(
            (p) => !p.isDev && typeof p.pluginKey === "string" && p.pluginKey.endsWith(".wallet"),
          );
          targetKey = match?.pluginKey ?? null;
        } catch {
          targetKey = null;
        }
      }

      if (targetKey) {
        const updRes = await runOrcaCliJson(["plugin", "update", targetKey, "--json"]);
        if (updRes.ok && updRes.stdout) {
          try {
            const parsed = JSON.parse(updRes.stdout) as { ok?: boolean };
            if (parsed.ok) {
              return { ok: true, updated: true, message: `已更新至 v${upd.version}` };
            }
          } catch {
            // fall through to fallback
          }
        }
      }

      return {
        ok: false,
        fallbackUrl:
          upd.downloadUrl && isAllowedExternalUrl(upd.downloadUrl, apiOrigin)
            ? upd.downloadUrl
            : undefined,
        message: "自动更新未完成，请在 Orca 插件设置中更新",
      };
    } finally {
      updatingPlugin = false;
      orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);
    }
  };

  // Panel RPC handlers
  orca.panels.handle("wallet:getState", () => buildSummary() as unknown as JsonValue);
  orca.panels.handle("wallet:panelOpened", async () => {
    if (!accessToken) return buildSummary() as unknown as JsonValue;
    const ttlMs = Math.max(30, currentConfig().policy.overviewCacheSec || 300) * 1000;
    if (Date.now() - cache.lastOverviewAtMs > ttlMs) {
      void fetchOverviewRemote(false);
    }
    return buildSummary() as unknown as JsonValue;
  });
  orca.panels.handle("wallet:refresh", async () => {
    const next = await fetchOverviewRemote(true);
    return next as unknown as JsonValue;
  });
  orca.panels.handle("wallet:toggleMask", async () => {
    cache = { ...cache, masked: !cache.masked };
    const next = await emitCurrent(true);
    return next as unknown as JsonValue;
  });
  orca.panels.handle("wallet:startBrowserAuth", async () => {
    const res = await startBrowserAuth();
    return res as unknown as JsonValue;
  });
  orca.panels.handle("wallet:cancelBrowserAuth", async () => {
    teardownPendingAuth();
    const next = await emitCurrent(false);
    return next as unknown as JsonValue;
  });
  orca.panels.handle("wallet:completeManualCode", async (input): Promise<JsonValue> => {
    const code = asString(asRecord(input).code).trim();
    if (!code) {
      return { ok: false, error: "请输入授权码" } satisfies CompleteCodeResult as unknown as JsonValue;
    }
    if (manualCodeInFlight) {
      return { ok: false, error: "正在校验授权码，请稍候" } satisfies CompleteCodeResult as unknown as JsonValue;
    }
    if (!activeAuthSession || activeAuthSession.consumed) {
      return {
        ok: false,
        error: "授权会话已过期，请点击「重新打开浏览器」",
      } satisfies CompleteCodeResult as unknown as JsonValue;
    }
    manualCodeInFlight = true;
    try {
      const res = await exchangeCodeForToken(code, activeAuthSession.codeVerifier);
      if (res.ok) {
        teardownPendingAuth();
        await emitCurrent(false);
      }
      return res as unknown as JsonValue;
    } finally {
      manualCodeInFlight = false;
    }
  });
  orca.panels.handle("wallet:applyUpdate", async () => {
    const res = await applyPluginUpdate();
    return res as unknown as JsonValue;
  });
  orca.panels.handle("wallet:snoozeUpdate", async () => {
    cache = { ...cache, snoozedUntilMs: Date.now() + SNOOZE_MS };
    const next = await emitCurrent(true);
    return next as unknown as JsonValue;
  });
  orca.panels.handle("wallet:ignoreUpdateVersion", async (input) => {
    const version = asString(asRecord(input).version).trim();
    cache = { ...cache, ignoredUpdateVersion: version || null };
    const next = await emitCurrent(true);
    return next as unknown as JsonValue;
  });

  // Commands (accessible via Command Palette and Status Bar)
  orca.commands.register("wallet.refresh", async () => {
    await fetchOverviewRemote(true);
  });
  orca.commands.register("wallet.togglePrivacy", async () => {
    cache = { ...cache, masked: !cache.masked };
    await emitCurrent(true);
  });
  orca.commands.register("wallet.signOut", async () => {
    await signOut();
  });

  orca.settings.onDidChange((change) => {
    if (change.key === "apiOrigin") {
      void readEffectiveApiOrigin().then((nextOrigin) => {
        apiOrigin = nextOrigin;
        summaryEtag = null;
        overviewEtag = null;
        cache = { ...cache, config: null, lastOverviewAtMs: 0 };
        void emitCurrent(true);
        if (accessToken) void fetchOverviewRemote(false);
      });
    }
  });

  // Render cached balance immediately (0ms perceived startup), then refresh asynchronously.
  await syncStatusBar(buildSummary());
  if (accessToken) {
    void fetchOverviewRemote(false).finally(() => {
      if (accessToken) scheduleNextPoll();
    });
  }
}
