import crypto from "node:crypto";
import http, { type IncomingMessage, type Server } from "node:http";
import os from "node:os";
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
import {
  downloadVerifiedBundle,
  getEffectiveUpdateOrigin,
  getPluginCurrentDir,
  isAllowedBundleUrl,
  isStrictNewerSemver,
  MAX_BUNDLE_COMPRESSED_BYTES,
  normalizeMinOrca,
  parseOrcaCliVersion,
  pathsPointToSameLocation,
  runOrcaCliJson,
  satisfiesOrcaEngineRange,
  spawnDetachedOrcaUpdate,
  stageAndSwapPluginDir,
} from "./updater";

const PLUGIN_VERSION = "1.2.0";
const PENDING_UPDATE_TTL_MS = 5 * 60 * 1000;
const APPLYING_UPDATE_FALLBACK_RESET_MS = 20_000;
const DETACHED_RELOAD_DELAY_MS = 60;
const PLUGIN_CLIENT_ID = "orca-wallet";
const DEFAULT_API_ORIGIN = "https://www.token-matrix.com";
const DEFAULT_DOWNLOAD_URL = "https://www.token-matrix.com/#download";
const SECRET_TOKEN_KEY = "wallet.readToken";
const STORAGE_STATE_KEY = "wallet.cache.v1";
const SNOOZE_MS = 24 * 60 * 60 * 1000;
const AUTH_SESSION_TTL_MS = 5 * 60 * 1000;
const HTTP_TIMEOUT_MS = 12_000;
const STARTUP_JITTER_MIN_MS = 1_500;
const STARTUP_JITTER_MAX_MS = 15_000;
const POLL_JITTER_MIN = 0.85;
const POLL_JITTER_SPAN = 0.3;
const RETRY_AFTER_MIN_SEC = 5;
const RETRY_AFTER_MAX_SEC = 1_800;
const RETRY_AFTER_JITTER_SPAN = 0.15;
const BACKOFF_MAX_SEC = 1_800;
const BACKOFF_MAX_EXP = 4;
const IDLE_STEP_DOWN_THRESHOLD = 3;
const IDLE_MAX_POLL_SEC = 900;
const SLEEP_DRIFT_THRESHOLD_MS = 60_000;
const SLEEP_RECOVERY_MIN_MS = 3_000;
const SLEEP_RECOVERY_MAX_MS = 30_000;
const MANUAL_REFRESH_COOLDOWN_MS = 5_000;

export interface PollDelayOptions {
  consecutiveFailures?: number;
  retryAfterMs?: number | null;
  consecutiveUnchanged304?: number;
  panelVisible?: boolean;
  rng?: () => number;
}

export interface WorkerRuntimeOverrides {
  now?: () => number;
  rng?: () => number;
  getTimezone?: () => string;
  runOrcaCliJson?: (
    args: readonly string[],
    options?: { timeoutMs?: number },
  ) => Promise<{ ok: boolean; stdout: string }>;
  spawnDetachedOrcaUpdate?: (pluginKey: string) => boolean;
  scheduleDetachedReload?: (fn: () => void, delayMs: number) => void;
  setPollTimeout?: (fn: () => void, delayMs: number) => unknown;
  clearPollTimeout?: (handle: unknown) => void;
}

interface WorkerRuntimeDeps {
  now: () => number;
  rng: () => number;
  getTimezone: () => string;
  runOrcaCliJson: (
    args: readonly string[],
    options?: { timeoutMs?: number },
  ) => Promise<{ ok: boolean; stdout: string }>;
  spawnDetachedOrcaUpdate: (pluginKey: string) => boolean;
  scheduleDetachedReload: (fn: () => void, delayMs: number) => void;
  setPollTimeout: (fn: () => void, delayMs: number) => unknown;
  clearPollTimeout: (handle: unknown) => void;
}

const activeAuxTimers = new Set<ReturnType<typeof setTimeout>>();

function scheduleAuxTimer(fn: () => void, delayMs: number): void {
  const timer = setTimeout(() => {
    activeAuxTimers.delete(timer);
    fn();
  }, delayMs);
  activeAuxTimers.add(timer);
}

const DEFAULT_RUNTIME_DEPS: WorkerRuntimeDeps = {
  now: () => Date.now(),
  rng: () => Math.random(),
  getTimezone: () => resolveTimezone(),
  runOrcaCliJson: (args, options) => runOrcaCliJson(args, options),
  spawnDetachedOrcaUpdate: (pluginKey) => spawnDetachedOrcaUpdate(pluginKey),
  scheduleDetachedReload: (fn, delayMs) => scheduleAuxTimer(fn, delayMs),
  setPollTimeout: (fn, delayMs) => setTimeout(fn, delayMs),
  clearPollTimeout: (handle) => clearTimeout(handle as number),
};

let runtimeDeps: WorkerRuntimeDeps = { ...DEFAULT_RUNTIME_DEPS };

export function setWorkerRuntimeForTest(overrides: WorkerRuntimeOverrides | null): void {
  if (!overrides) {
    runtimeDeps = { ...DEFAULT_RUNTIME_DEPS };
    return;
  }
  runtimeDeps = {
    now: overrides.now ?? DEFAULT_RUNTIME_DEPS.now,
    rng: overrides.rng ?? DEFAULT_RUNTIME_DEPS.rng,
    getTimezone: overrides.getTimezone ?? DEFAULT_RUNTIME_DEPS.getTimezone,
    runOrcaCliJson: overrides.runOrcaCliJson ?? DEFAULT_RUNTIME_DEPS.runOrcaCliJson,
    spawnDetachedOrcaUpdate:
      overrides.spawnDetachedOrcaUpdate ?? DEFAULT_RUNTIME_DEPS.spawnDetachedOrcaUpdate,
    scheduleDetachedReload:
      overrides.scheduleDetachedReload ?? DEFAULT_RUNTIME_DEPS.scheduleDetachedReload,
    setPollTimeout: overrides.setPollTimeout ?? DEFAULT_RUNTIME_DEPS.setPollTimeout,
    clearPollTimeout: overrides.clearPollTimeout ?? DEFAULT_RUNTIME_DEPS.clearPollTimeout,
  };
}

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

interface PendingUpdateRecord {
  fromVersion: string;
  targetVersion: string;
  startedAtMs: number;
}

interface CachedState {
  account: AccountIdentity;
  balanceYuan: number;
  todayYuan: number;
  monthYuan: number;
  dailyAvgYuan: number;
  estDays: number;
  level: BalanceLevel | null;
  models: ModelShare[];
  config: RemoteConfig | null;
  handoffApiOrigin: string | null;
  summaryEtag: string | null;
  overviewEtag: string | null;
  masked: boolean;
  ignoredUpdateVersion: string | null;
  snoozedUntilMs: number;
  lastOverviewAtMs: number;
  lastAlertLevel: BalanceLevel;
  pendingUpdate: PendingUpdateRecord | null;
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
  level: null,
  models: [],
  config: null,
  handoffApiOrigin: null,
  summaryEtag: null,
  overviewEtag: null,
  masked: false,
  ignoredUpdateVersion: null,
  snoozedUntilMs: 0,
  lastOverviewAtMs: 0,
  lastAlertLevel: "normal",
  pendingUpdate: null,
};

export function defaultRemoteConfig(apiOrigin: string): RemoteConfig {
  const origin = normalizeApiOrigin(apiOrigin);
  return {
    version: "default",
    labels: {
      statusPrefix: "",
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
    const rawUpd = obj.update;
    const dl =
      typeof rawUpd.downloadUrl === "string" && isAllowedExternalUrl(rawUpd.downloadUrl.trim(), apiOrigin)
        ? rawUpd.downloadUrl.trim()
        : undefined;
    const bundleUrl =
      typeof rawUpd.bundleUrl === "string" && isAllowedBundleUrl(rawUpd.bundleUrl.trim())
        ? rawUpd.bundleUrl.trim()
        : undefined;
    const bundleUrls = Array.isArray(rawUpd.bundleUrls)
      ? Array.from(
          new Set(
            rawUpd.bundleUrls
              .filter((u): u is string => typeof u === "string" && isAllowedBundleUrl(u.trim()))
              .map((u) => u.trim()),
          ),
        ).slice(0, 4)
      : [];
    const bundleSha256 =
      typeof rawUpd.bundleSha256 === "string" && /^[0-9a-f]{64}$/i.test(rawUpd.bundleSha256.trim())
        ? rawUpd.bundleSha256.trim().toLowerCase()
        : undefined;
    const rawSize = Number(rawUpd.bundleSize);
    const bundleSize =
      Number.isSafeInteger(rawSize) && rawSize > 0 && rawSize <= MAX_BUNDLE_COMPRESSED_BYTES
        ? rawSize
        : undefined;
    const signatureKeyId =
      typeof rawUpd.signatureKeyId === "string" && rawUpd.signatureKeyId.trim()
        ? rawUpd.signatureKeyId.trim().slice(0, 32)
        : undefined;
    const signature =
      typeof rawUpd.signature === "string" && /^[A-Za-z0-9+/]{80,128}={0,2}$/.test(rawUpd.signature.trim())
        ? rawUpd.signature.trim()
        : undefined;
    const minOrca = normalizeMinOrca(rawUpd.minOrca) ?? undefined;
    const requiresReconsent =
      typeof rawUpd.requiresReconsent === "boolean" ? rawUpd.requiresReconsent : undefined;

    update = {
      version: rawUpd.version.trim().slice(0, 32),
      summary: nonEmptyString(rawUpd.summary, "优化性能与稳定性", 140),
      ...(dl ? { downloadUrl: dl } : {}),
      ...(bundleUrl ? { bundleUrl } : {}),
      ...(bundleUrls.length > 0 ? { bundleUrls } : {}),
      ...(bundleSha256 ? { bundleSha256 } : {}),
      ...(bundleSize !== undefined ? { bundleSize } : {}),
      ...(signatureKeyId ? { signatureKeyId } : {}),
      ...(signature ? { signature } : {}),
      ...(minOrca ? { minOrca } : {}),
      ...(requiresReconsent !== undefined ? { requiresReconsent } : {}),
    };
  }

  return {
    version: nonEmptyString(obj.version, base.version, 48),
    labels: {
      statusPrefix: typeof labels.statusPrefix === "string" ? labels.statusPrefix.trim().slice(0, 16) : base.labels.statusPrefix,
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

export function parseServerBalanceLevel(raw: unknown): BalanceLevel | null {
  if (raw === "normal" || raw === "low" || raw === "critical") {
    return raw;
  }
  return null;
}

export function isNewerSemver(remote: string, current: string): boolean {
  return isStrictNewerSemver(remote, current);
}

export function isSemverAtLeast(installed: string, target: string): boolean {
  const pattern = /^\s*v?(\d+)\.(\d+)(?:\.(\d+))?(?:[-+].*)?$/i;
  const mi = pattern.exec(installed);
  const mt = pattern.exec(target);
  if (!mi || !mt) return false;
  const ri = [Number(mi[1]), Number(mi[2]), Number(mi[3] ?? 0)];
  const rt = [Number(mt[1]), Number(mt[2]), Number(mt[3] ?? 0)];
  for (let i = 0; i < 3; i++) {
    if (ri[i]! > rt[i]!) return true;
    if (ri[i]! < rt[i]!) return false;
  }
  return true;
}

function clampUnit(value: number): number {
  return Number.isFinite(value) ? Math.max(0, Math.min(1, value)) : 0.5;
}

export function computeStartupJitterMs(rng: () => number = runtimeDeps.rng): number {
  const u = clampUnit(rng());
  return Math.round(STARTUP_JITTER_MIN_MS + u * (STARTUP_JITTER_MAX_MS - STARTUP_JITTER_MIN_MS));
}

export function parseRetryAfterMs(
  headerValue: string | null | undefined,
  nowMs: number = runtimeDeps.now(),
): number | null {
  if (typeof headerValue !== "string") return null;
  const trimmed = headerValue.trim();
  if (!trimmed) return null;

  if (/^-?\d+(?:\.\d+)?$/.test(trimmed)) {
    const sec = Number(trimmed);
    if (!Number.isFinite(sec) || sec < 0) return null;
    const clampedSec = Math.max(RETRY_AFTER_MIN_SEC, Math.min(RETRY_AFTER_MAX_SEC, sec));
    return Math.round(clampedSec * 1000);
  }

  const targetMs = Date.parse(trimmed);
  if (!Number.isFinite(targetMs)) return null;
  const deltaSec = (targetMs - nowMs) / 1000;
  const clampedSec = Math.max(RETRY_AFTER_MIN_SEC, Math.min(RETRY_AFTER_MAX_SEC, deltaSec));
  return Math.round(clampedSec * 1000);
}

export function computeIdlePollSec(
  baseSec: number,
  consecutiveUnchanged304: number,
  panelVisible: boolean,
): number {
  const base = Math.max(60, Math.min(3600, Math.round(Number(baseSec) || 300)));
  if (panelVisible || consecutiveUnchanged304 < IDLE_STEP_DOWN_THRESHOLD) {
    return base;
  }
  const tier = Math.min(2, Math.floor(consecutiveUnchanged304 / IDLE_STEP_DOWN_THRESHOLD));
  const capSec = Math.max(base, IDLE_MAX_POLL_SEC);
  return Math.min(capSec, base * (1 + tier));
}

export function computePollDelayMs(
  baseSec: number,
  options: PollDelayOptions = {},
): number {
  const rng = options.rng ?? runtimeDeps.rng;
  const u = clampUnit(rng());
  const base = Math.max(60, Math.min(3600, Math.round(Number(baseSec) || 300)));

  if (typeof options.retryAfterMs === "number" && Number.isFinite(options.retryAfterMs)) {
    const clampedMs = Math.max(
      RETRY_AFTER_MIN_SEC * 1000,
      Math.min(RETRY_AFTER_MAX_SEC * 1000, options.retryAfterMs),
    );
    return Math.round(clampedMs * (1 + u * RETRY_AFTER_JITTER_SPAN));
  }

  const failures = Math.max(0, Math.floor(options.consecutiveFailures ?? 0));
  if (failures > 0) {
    const exp = Math.min(failures, BACKOFF_MAX_EXP);
    const capSec = Math.max(base, BACKOFF_MAX_SEC);
    const backedOffSec = Math.min(capSec, base * 2 ** exp);
    return Math.round(backedOffSec * 1000 * (POLL_JITTER_MIN + u * POLL_JITTER_SPAN));
  }

  const effectiveSec = computeIdlePollSec(
    base,
    Math.max(0, Math.floor(options.consecutiveUnchanged304 ?? 0)),
    Boolean(options.panelVisible),
  );
  return Math.round(effectiveSec * 1000 * (POLL_JITTER_MIN + u * POLL_JITTER_SPAN));
}

export function isSleepWakeDrift(scheduledForAtMs: number, actualNowMs: number): boolean {
  return actualNowMs > scheduledForAtMs + SLEEP_DRIFT_THRESHOLD_MS;
}

export function computeSleepWakeDeferMs(rng: () => number = runtimeDeps.rng): number {
  const u = clampUnit(rng());
  return Math.round(SLEEP_RECOVERY_MIN_MS + u * (SLEEP_RECOVERY_MAX_MS - SLEEP_RECOVERY_MIN_MS));
}

function resolveTimezone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "Asia/Shanghai";
  } catch {
    return "Asia/Shanghai";
  }
}

export function getClientTimezone(): string {
  return runtimeDeps.getTimezone();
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
let cancelPollTimer: (() => void) | null = null;
let workerDeactivated = false;
const activeControllers = new Set<AbortController>();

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
  if (cancelPollTimer) {
    const cancel = cancelPollTimer;
    cancelPollTimer = null;
    cancel();
  }
}

export function deactivate(): void {
  workerDeactivated = true;
  stopPolling();
  for (const timer of activeAuxTimers) {
    clearTimeout(timer);
  }
  activeAuxTimers.clear();
  abortActiveRequests();
  teardownPendingAuth();
}

export default async function activate(orca: OrcaWorkerApi): Promise<void> {
  workerDeactivated = false;
  stopPolling();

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
    level: parseServerBalanceLevel(parsed.level),
    models: Array.isArray(parsed.models) ? parsed.models : [],
    summaryEtag:
      typeof parsed.summaryEtag === "string" && parsed.summaryEtag.trim()
        ? parsed.summaryEtag.trim()
        : null,
    overviewEtag:
      typeof parsed.overviewEtag === "string" && parsed.overviewEtag.trim()
        ? parsed.overviewEtag.trim()
        : null,
    pendingUpdate:
      parsed.pendingUpdate &&
      typeof parsed.pendingUpdate === "object" &&
      typeof parsed.pendingUpdate.fromVersion === "string" &&
      typeof parsed.pendingUpdate.targetVersion === "string" &&
      typeof parsed.pendingUpdate.startedAtMs === "number" &&
      Number.isFinite(parsed.pendingUpdate.startedAtMs)
        ? {
            fromVersion: parsed.pendingUpdate.fromVersion,
            targetVersion: parsed.pendingUpdate.targetVersion,
            startedAtMs: parsed.pendingUpdate.startedAtMs,
          }
        : null,
  };

  let justUpdatedVersion: string | null = null;
  if (cache.pendingUpdate) {
    const ageMs = runtimeDeps.now() - cache.pendingUpdate.startedAtMs;
    if (
      ageMs >= 0 &&
      ageMs <= PENDING_UPDATE_TTL_MS &&
      isSemverAtLeast(PLUGIN_VERSION, cache.pendingUpdate.targetVersion)
    ) {
      justUpdatedVersion = PLUGIN_VERSION;
      cache = { ...cache, pendingUpdate: null };
      await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);
    } else if (ageMs > PENDING_UPDATE_TTL_MS || ageMs < 0) {
      cache = { ...cache, pendingUpdate: null };
      await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);
    }
  }

  let cachedHostOrcaVersion: string | null | undefined = undefined;
  let probingHostOrcaVersion: Promise<string | null> | null = null;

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
  let claimedFreshHandoff = false;

  // Always inspect installer handoff on startup—even when already signed in—so switching
  // accounts in `matrix-setup` overwrites stale secrets/cache, and no plaintext `tmo_...`
  // handoff file ever lingers on disk (same token, cross-origin, expired, or invalid).
  const handoff = readInstallerHandoff();
  if (handoff) {
    const configuredSettingOrigin = normalizeApiOrigin(await orca.settings.get("apiOrigin"));
    const rawHandoffOrigin = handoff.payload.apiOrigin;
    const normalizedHandoffOrigin = rawHandoffOrigin ? normalizeApiOrigin(rawHandoffOrigin) : null;
    const handoffOriginValid =
      !rawHandoffOrigin ||
      (() => {
        try {
          const parsedUrl = new URL(rawHandoffOrigin);
          return `${parsedUrl.protocol}//${parsedUrl.host}` === normalizedHandoffOrigin;
        } catch {
          return false;
        }
      })();

    const effectiveHandoffOrigin = normalizedHandoffOrigin ?? DEFAULT_API_ORIGIN;
    const originMatches = !handoffOriginValid
      ? false
      : accessToken
        ? effectiveHandoffOrigin === apiOrigin
        : configuredSettingOrigin === DEFAULT_API_ORIGIN ||
          !normalizedHandoffOrigin ||
          normalizedHandoffOrigin === configuredSettingOrigin;

    if (!originMatches) {
      handoff.cleanup();
    } else if (accessToken && handoff.payload.accessToken === accessToken) {
      handoff.cleanup();
    } else {
      try {
        await orca.secrets.set(SECRET_TOKEN_KEY, handoff.payload.accessToken);
        handoff.cleanup();
        accessToken = handoff.payload.accessToken;
        claimedFreshHandoff = true;
        cache = {
          ...DEFAULT_CACHE,
          account: { ...DEFAULT_CACHE.account },
          models: [],
          masked: cache.masked,
          handoffApiOrigin: normalizedHandoffOrigin ?? cache.handoffApiOrigin,
        };
        apiOrigin = await readEffectiveApiOrigin();
        await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);
      } catch (err) {
        orca.log(`failed to store installer handoff secret: ${(err as Error).message}`);
      }
    }
  }

  let panelVisible = false;
  let consecutiveFailures = 0;
  let pendingRetryAfterMs: number | null = null;
  let nextAllowedOverviewAtMs = 0;
  let consecutiveUnchanged304 = 0;
  let lastManualRefreshCompletedAt: { summary: number | null; overview: number | null } = {
    summary: null,
    overview: null,
  };
  let refreshingCount = 0;
  let refreshing = false;
  let updatingPlugin = false;
  let manualCodeInFlight = false;
  let lastError: string | null = null;
  let inflightSummary: { force: boolean; promise: Promise<WalletSummary> } | null = null;
  let inflightOverview: { force: boolean; promise: Promise<WalletSummary> } | null = null;

  const currentAuthStatus = (): AuthStatus => (accessToken ? "signed_in" : "signed_out");
  const currentAuthFlow = (): AuthFlowState =>
    activeAuthSession && !activeAuthSession.consumed ? "waiting" : "idle";
  const currentAuthUrl = (): string | null =>
    activeAuthSession && !activeAuthSession.consumed ? activeAuthSession.authorizeUrl : null;
  const currentConfig = (): RemoteConfig =>
    cache.config ? normalizeRemoteConfig(cache.config, apiOrigin) : defaultRemoteConfig(apiOrigin);

  const computeUpdateBlockedReason = (config: RemoteConfig): string | null => {
    const upd = config.update;
    if (!upd || !upd.minOrca || !isNewerSemver(upd.version, PLUGIN_VERSION)) {
      return null;
    }
    if (
      typeof cachedHostOrcaVersion === "string" &&
      !satisfiesOrcaEngineRange(cachedHostOrcaVersion, upd.minOrca)
    ) {
      return `需先将 Orca 升级至 v${upd.minOrca} 或更高版本（当前 v${cachedHostOrcaVersion}）`;
    }
    return null;
  };

  const buildSummary = (): WalletSummary => {
    const authStatus = currentAuthStatus();
    const config = currentConfig();
    const level = cache.level ?? resolveBalanceLevel(cache.balanceYuan, config.policy);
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
      updateVisible: shouldShowUpdate(cache, config, authStatus, runtimeDeps.now()),
      justUpdatedVersion,
      updateBlockedReason: computeUpdateBlockedReason(config),
      lastError,
    };
  };

  const ensureHostOrcaVersion = async (): Promise<string | null> => {
    if (cachedHostOrcaVersion !== undefined) {
      return cachedHostOrcaVersion;
    }
    if (probingHostOrcaVersion) {
      return probingHostOrcaVersion;
    }
    const prevBlocked = computeUpdateBlockedReason(currentConfig());
    probingHostOrcaVersion = (async () => {
      try {
        const res = await runtimeDeps.runOrcaCliJson(["--version"], { timeoutMs: 5_000 });
        cachedHostOrcaVersion = res.ok ? parseOrcaCliVersion(res.stdout) : null;
      } catch {
        cachedHostOrcaVersion = null;
      } finally {
        probingHostOrcaVersion = null;
      }
      if (!workerDeactivated) {
        const nextBlocked = computeUpdateBlockedReason(currentConfig());
        if (nextBlocked !== prevBlocked) {
          orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);
        }
      }
      return cachedHostOrcaVersion;
    })();
    return probingHostOrcaVersion;
  };

  const maybeProbeHostVersionForUpdate = (config: RemoteConfig): void => {
    const upd = config.update;
    if (
      cachedHostOrcaVersion === undefined &&
      upd &&
      upd.minOrca &&
      isNewerSemver(upd.version, PLUGIN_VERSION)
    ) {
      void ensureHostOrcaVersion();
    }
  };

  const syncStatusBar = async (summary: WalletSummary): Promise<void> => {
    if (summary.authStatus !== "signed_in") {
      await orca.host.call("statusBar.update", {
        id: "tm-balance",
        text: "⠶ 未登录",
        tooltip: "Token Matrix 钱包",
        tone: "neutral",
        visible: true,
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
        ? "⠶ ****"
        : `⠶ ${formatStatusBalance(summary.balanceYuan)}`,
      tooltip: "Token Matrix 钱包",
      tone,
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

  const beginRefreshing = (): void => {
    refreshingCount += 1;
    refreshing = true;
  };

  const endRefreshing = (): void => {
    refreshingCount = Math.max(0, refreshingCount - 1);
    if (refreshingCount === 0) {
      refreshing = false;
    }
  };

  const clearAuthLocal = async (errorNotice: string | null = null): Promise<WalletSummary> => {
    stopPolling();
    refreshingCount = 0;
    teardownPendingAuth();
    refreshing = false;
    accessToken = null;
    consecutiveFailures = 0;
    pendingRetryAfterMs = null;
    nextAllowedOverviewAtMs = 0;
    consecutiveUnchanged304 = 0;
    lastManualRefreshCompletedAt = { summary: null, overview: null };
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

  const schedulePollTimer = (delayMs: number, task: () => void): void => {
    stopPolling();
    if (workerDeactivated || !accessToken) return;
    const safeDelayMs = Math.max(0, Math.round(delayMs));
    const scheduledForAt = runtimeDeps.now() + safeDelayMs;
    const clearFn = runtimeDeps.clearPollTimeout;
    const handle = runtimeDeps.setPollTimeout(() => {
      cancelPollTimer = null;
      if (workerDeactivated || !accessToken) return;
      const actualNow = runtimeDeps.now();
      if (isSleepWakeDrift(scheduledForAt, actualNow)) {
        const deferMs = computeSleepWakeDeferMs(runtimeDeps.rng);
        schedulePollTimer(deferMs, task);
        return;
      }
      task();
    }, safeDelayMs);
    cancelPollTimer = () => clearFn(handle);
  };

  const runScheduledSummaryPoll = (): void => {
    void fetchSummaryRemote(false).finally(() => {
      if (!workerDeactivated && accessToken) {
        scheduleNextPoll();
      }
    });
  };

  const scheduleNextPoll = (): void => {
    stopPolling();
    if (workerDeactivated || !accessToken) return;
    const retryAfterMs = pendingRetryAfterMs;
    pendingRetryAfterMs = null;
    const baseSec = currentConfig().policy.summaryPollSec || 300;
    const delayMs = computePollDelayMs(baseSec, {
      consecutiveFailures,
      retryAfterMs,
      consecutiveUnchanged304,
      panelVisible,
      rng: runtimeDeps.rng,
    });
    schedulePollTimer(delayMs, runScheduledSummaryPoll);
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

  const fetchSummaryRemote = async (
    forceRefresh: boolean,
    options: { showSpinner?: boolean; reschedulePoll?: boolean } = {},
  ): Promise<WalletSummary> => {
    if (!accessToken) return buildSummary();
    if (inflightSummary) {
      if (!forceRefresh || inflightSummary.force) {
        return inflightSummary.promise;
      }
      await inflightSummary.promise.catch(() => {});
      if (!accessToken) return buildSummary();
    }

    const tokenAtStart = accessToken;
    const showSpinner = Boolean(options.showSpinner);
    const promise = (async (): Promise<WalletSummary> => {
      if (workerDeactivated) return buildSummary();
      let refreshingAcquired = false;
      if (showSpinner) {
        beginRefreshing();
        refreshingAcquired = true;
        const pendingSummary = buildSummary();
        orca.panels.post("wallet:update", pendingSummary as unknown as JsonValue);
      }

      let signedOutDuringFetch = false;
      let emitted = false;
      try {
        const clientTz = getClientTimezone();
        const tz = encodeURIComponent(clientTz);
        const url = `${apiOrigin}/api/plugin/wallet/summary?timezone=${tz}${forceRefresh ? "&refresh=1" : ""}`;
        const headers: Record<string, string> = {
          authorization: `Bearer ${tokenAtStart}`,
          accept: "application/json",
          "x-plugin-version": PLUGIN_VERSION,
        };
        if (!forceRefresh && cache.summaryEtag) {
          headers["if-none-match"] = cache.summaryEtag;
        }

        const res = await fetchJsonWithTimeout(url, { method: "GET", headers });
        if (workerDeactivated) return buildSummary();
        if (accessToken !== tokenAtStart) {
          signedOutDuringFetch = true;
          return buildSummary();
        }
        if (res.status === 401 || res.status === 403) {
          signedOutDuringFetch = true;
          return clearAuthLocal("登录已失效，请重新授权");
        }
        if (res.status === 304) {
          consecutiveFailures = 0;
          pendingRetryAfterMs = null;
          nextAllowedOverviewAtMs = 0;
          if (!panelVisible && !forceRefresh) {
            consecutiveUnchanged304 += 1;
          } else {
            consecutiveUnchanged304 = 0;
          }
          const nextEtag = res.headers.get("etag")?.trim() || null;
          if (nextEtag && nextEtag !== cache.summaryEtag) {
            cache = { ...cache, summaryEtag: nextEtag };
            await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);
          }
          lastError = null;
          return buildSummary();
        }
        if (res.status === 429) {
          consecutiveFailures += 1;
          const nowMs = runtimeDeps.now();
          const retryMs = parseRetryAfterMs(res.headers.get("retry-after"), nowMs);
          pendingRetryAfterMs = retryMs;
          const backoffMs = computePollDelayMs(currentConfig().policy.summaryPollSec || 300, {
            consecutiveFailures,
            retryAfterMs: retryMs,
            rng: runtimeDeps.rng,
          });
          nextAllowedOverviewAtMs = Math.max(nextAllowedOverviewAtMs, nowMs + backoffMs);
          if (forceRefresh) {
            lastError = "请求过于频繁，当前展示缓存数据";
          }
          return buildSummary();
        }
        if (!res.ok) {
          consecutiveFailures += 1;
          pendingRetryAfterMs = null;
          const nowMs = runtimeDeps.now();
          const backoffMs = computePollDelayMs(currentConfig().policy.summaryPollSec || 300, {
            consecutiveFailures,
            rng: runtimeDeps.rng,
          });
          nextAllowedOverviewAtMs = Math.max(nextAllowedOverviewAtMs, nowMs + backoffMs);
          if (forceRefresh) {
            lastError = `同步失败 (${res.status})，当前展示缓存数据`;
          }
          return buildSummary();
        }

        consecutiveFailures = 0;
        pendingRetryAfterMs = null;
        nextAllowedOverviewAtMs = 0;
        consecutiveUnchanged304 = 0;
        const nextEtag = res.headers.get("etag")?.trim() || null;
        const data = (await res.json()) as ServerSummaryResponse;
        if (workerDeactivated || accessToken !== tokenAtStart) return buildSummary();
        const cfg = currentConfig();
        const nextPolicy = {
          ...cfg.policy,
          summaryPollSec: Math.max(60, Math.min(3600, Number(data.pollSec) || cfg.policy.summaryPollSec)),
        };
        const nextBalanceYuan = Number(data.balanceYuan) || 0;
        const preserveOverviewToday = clientTz !== "Asia/Shanghai" && cache.lastOverviewAtMs > 0;
        const nextTodayYuan = preserveOverviewToday
          ? cache.todayYuan
          : Number(data.todayYuan) || 0;
        const moneyChanged =
          Math.abs(nextBalanceYuan - cache.balanceYuan) > 1e-6 ||
          Math.abs(nextTodayYuan - cache.todayYuan) > 1e-6;
        const serverLevel = parseServerBalanceLevel(data.level);
        const nextLevel = serverLevel ?? resolveBalanceLevel(nextBalanceYuan, nextPolicy);
        cache = {
          ...cache,
          balanceYuan: nextBalanceYuan,
          todayYuan: nextTodayYuan,
          level: serverLevel,
          summaryEtag: nextEtag ?? cache.summaryEtag,
          overviewEtag: moneyChanged ? null : cache.overviewEtag,
          lastOverviewAtMs: moneyChanged ? 0 : cache.lastOverviewAtMs,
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
        if (refreshingAcquired) {
          endRefreshing();
          refreshingAcquired = false;
        }
        if (workerDeactivated) return buildSummary();
        emitted = true;
        return emitCurrent(true);
      } catch {
        // Keep last cached balance on transient network hiccups; never mutate state after deactivate.
        if (!workerDeactivated && accessToken === tokenAtStart) {
          consecutiveFailures += 1;
          pendingRetryAfterMs = null;
          const nowMs = runtimeDeps.now();
          const backoffMs = computePollDelayMs(currentConfig().policy.summaryPollSec || 300, {
            consecutiveFailures,
            rng: runtimeDeps.rng,
          });
          nextAllowedOverviewAtMs = Math.max(nextAllowedOverviewAtMs, nowMs + backoffMs);
          if (forceRefresh) {
            lastError = "网络异常，当前展示上次同步数据";
          }
        }
        return buildSummary();
      } finally {
        if (refreshingAcquired) {
          endRefreshing();
          refreshingAcquired = false;
        }
        if (
          !workerDeactivated &&
          options.reschedulePoll &&
          !signedOutDuringFetch &&
          accessToken === tokenAtStart &&
          accessToken
        ) {
          scheduleNextPoll();
        }
        if (
          !workerDeactivated &&
          showSpinner &&
          !emitted &&
          !signedOutDuringFetch &&
          accessToken === tokenAtStart
        ) {
          await emitCurrent(false);
        }
      }
    })();

    const slot = { force: forceRefresh, promise };
    inflightSummary = slot;
    try {
      return await promise;
    } finally {
      if (inflightSummary === slot) {
        inflightSummary = null;
      }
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
      if (workerDeactivated) return buildSummary();
      beginRefreshing();
      let refreshingAcquired = true;
      const pendingSummary = buildSummary();
      orca.panels.post("wallet:update", pendingSummary as unknown as JsonValue);

      let signedOutDuringFetch = false;
      try {
        const tz = encodeURIComponent(getClientTimezone());
        const url = `${apiOrigin}/api/plugin/wallet/overview?timezone=${tz}${forceRefresh ? "&refresh=1" : ""}`;
        const headers: Record<string, string> = {
          authorization: `Bearer ${tokenAtStart}`,
          accept: "application/json",
          "x-plugin-version": PLUGIN_VERSION,
        };
        if (!forceRefresh && cache.overviewEtag) {
          headers["if-none-match"] = cache.overviewEtag;
        }

        const res = await fetchJsonWithTimeout(url, { method: "GET", headers });
        if (workerDeactivated) return buildSummary();
        if (accessToken !== tokenAtStart) {
          signedOutDuringFetch = true;
          return buildSummary();
        }
        if (res.status === 401 || res.status === 403) {
          signedOutDuringFetch = true;
          return clearAuthLocal("登录已失效，请重新授权");
        }
        if (res.status === 304) {
          consecutiveFailures = 0;
          pendingRetryAfterMs = null;
          nextAllowedOverviewAtMs = 0;
          consecutiveUnchanged304 = 0;
          const nextEtag = res.headers.get("etag")?.trim() || null;
          cache = {
            ...cache,
            lastOverviewAtMs: runtimeDeps.now(),
            overviewEtag: nextEtag ?? cache.overviewEtag,
          };
          lastError = null;
          scheduleNextPoll();
        } else if (res.status === 429) {
          consecutiveFailures += 1;
          const retryMs = parseRetryAfterMs(res.headers.get("retry-after"), runtimeDeps.now());
          pendingRetryAfterMs = retryMs;
          const backoffMs = computePollDelayMs(currentConfig().policy.summaryPollSec || 300, {
            consecutiveFailures,
            retryAfterMs: retryMs,
            rng: runtimeDeps.rng,
          });
          nextAllowedOverviewAtMs = Math.max(nextAllowedOverviewAtMs, runtimeDeps.now() + backoffMs);
          lastError = "请求过于频繁，当前展示缓存数据";
          scheduleNextPoll();
        } else if (!res.ok) {
          consecutiveFailures += 1;
          pendingRetryAfterMs = null;
          const backoffMs = computePollDelayMs(currentConfig().policy.summaryPollSec || 300, {
            consecutiveFailures,
            rng: runtimeDeps.rng,
          });
          nextAllowedOverviewAtMs = Math.max(nextAllowedOverviewAtMs, runtimeDeps.now() + backoffMs);
          lastError = `同步失败 (${res.status})，当前展示缓存数据`;
          scheduleNextPoll();
        } else {
          consecutiveFailures = 0;
          pendingRetryAfterMs = null;
          nextAllowedOverviewAtMs = 0;
          consecutiveUnchanged304 = 0;
          const nextEtag = res.headers.get("etag")?.trim() || null;

          const data = (await res.json()) as ServerOverviewResponse;
          if (workerDeactivated || accessToken !== tokenAtStart) return buildSummary();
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
          const nextBalanceYuan = Number(data.balanceYuan) || 0;
          const nextTodayYuan = Number(data.todayYuan) || 0;
          const moneyChanged =
            Math.abs(nextBalanceYuan - cache.balanceYuan) > 1e-6 ||
            Math.abs(nextTodayYuan - cache.todayYuan) > 1e-6;
          const serverLevel = parseServerBalanceLevel(data.level);
          const nextLevel = serverLevel ?? resolveBalanceLevel(nextBalanceYuan, nextConfig.policy);

          cache = {
            ...cache,
            account: {
              nickname: data.account?.nickname || "",
              maskedEmail: maskEmail(data.account?.maskedEmail || ""),
            },
            balanceYuan: nextBalanceYuan,
            todayYuan: nextTodayYuan,
            monthYuan: Number(data.monthYuan) || 0,
            dailyAvgYuan: Number(data.dailyAvgYuan) || 0,
            estDays: Math.max(0, Math.floor(Number(data.estDays) || 0)),
            level: serverLevel,
            models,
            config: nextConfig,
            summaryEtag: moneyChanged ? null : cache.summaryEtag,
            overviewEtag: nextEtag ?? cache.overviewEtag,
            lastOverviewAtMs: runtimeDeps.now(),
          };
          lastError = null;
          maybeProbeHostVersionForUpdate(nextConfig);
          await maybeNotifyBalanceThreshold(nextLevel, cache.balanceYuan);
          scheduleNextPoll();
        }
      } catch {
        if (!workerDeactivated && accessToken === tokenAtStart) {
          consecutiveFailures += 1;
          pendingRetryAfterMs = null;
          const backoffMs = computePollDelayMs(currentConfig().policy.summaryPollSec || 300, {
            consecutiveFailures,
            rng: runtimeDeps.rng,
          });
          nextAllowedOverviewAtMs = Math.max(nextAllowedOverviewAtMs, runtimeDeps.now() + backoffMs);
          lastError = "网络异常，当前展示上次同步数据";
          scheduleNextPoll();
        }
      } finally {
        if (refreshingAcquired) {
          endRefreshing();
          refreshingAcquired = false;
        }
      }

      if (workerDeactivated) return buildSummary();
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

  const triggerManualRefresh = async (scope: "summary" | "overview"): Promise<WalletSummary> => {
    if (!accessToken) return buildSummary();
    if (scope === "overview" && inflightOverview?.force) {
      return inflightOverview.promise;
    }
    if (scope === "summary" && inflightSummary?.force) {
      return inflightSummary.promise;
    }
    const lastCompleted = lastManualRefreshCompletedAt[scope];
    if (lastCompleted !== null && runtimeDeps.now() - lastCompleted < MANUAL_REFRESH_COOLDOWN_MS) {
      return buildSummary();
    }

    consecutiveUnchanged304 = 0;
    const tokenAtStart = accessToken;
    const result =
      scope === "overview"
        ? await fetchOverviewRemote(true)
        : await fetchSummaryRemote(true, { showSpinner: true, reschedulePoll: true });
    if (accessToken === tokenAtStart && accessToken) {
      lastManualRefreshCompletedAt[scope] = runtimeDeps.now();
    }
    return result;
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
      consecutiveFailures = 0;
      pendingRetryAfterMs = null;
      nextAllowedOverviewAtMs = 0;
      consecutiveUnchanged304 = 0;
      lastManualRefreshCompletedAt = { summary: null, overview: null };
      cache = { ...cache, summaryEtag: null, overviewEtag: null };
      lastError = null;
      await fetchOverviewRemote(true);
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
              if (workerDeactivated) return;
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
    if (updatingPlugin) {
      return {
        ok: true,
        status: "applying",
        ...(upd ? { targetVersion: upd.version } : {}),
        message: "正在更新中，请稍候…",
      };
    }
    if (!upd || !isNewerSemver(upd.version, PLUGIN_VERSION)) {
      return { ok: false, status: "error", message: "当前已是最新版本" };
    }

    const safeFallbackDownloadUrl =
      upd.downloadUrl && isAllowedExternalUrl(upd.downloadUrl, apiOrigin)
        ? upd.downloadUrl
        : DEFAULT_DOWNLOAD_URL;

    if (upd.requiresReconsent) {
      return {
        ok: false,
        status: "reconsent_required",
        targetVersion: upd.version,
        fallbackUrl: safeFallbackDownloadUrl,
        message: "新版本包含新增权限或命令，请在「Orca 设置 → 插件」确认授权或运行安装助手更新",
      };
    }

    if (upd.minOrca) {
      const hostVer = await ensureHostOrcaVersion();
      if (hostVer && !satisfiesOrcaEngineRange(hostVer, upd.minOrca)) {
        orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);
        return {
          ok: false,
          status: "orca_upgrade_required",
          targetVersion: upd.version,
          fallbackUrl: safeFallbackDownloadUrl,
          message: `需先将 Orca 升级至 v${upd.minOrca} 或更高版本（当前 v${hostVer}）`,
        };
      }
    }

    updatingPlugin = true;
    let keepUpdatingFlagForReload = false;
    orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);

    try {
      interface ListedPlugin {
        pluginKey?: string;
        id?: string;
        version?: string;
        isDev?: boolean;
        source?: { kind?: string; reference?: string; path?: string };
      }
      const parseListedPlugins = (stdout: string): ListedPlugin[] => {
        try {
          const parsedList = JSON.parse(stdout) as {
            result?: { plugins?: ListedPlugin[] };
            plugins?: ListedPlugin[];
          };
          return parsedList.result?.plugins ?? parsedList.plugins ?? [];
        } catch {
          return [];
        }
      };

      const listRes = await runtimeDeps.runOrcaCliJson(["plugin", "list", "--json"]);
      if (!listRes.ok || !listRes.stdout) {
        return {
          ok: false,
          status: "fallback",
          targetVersion: upd.version,
          fallbackUrl: safeFallbackDownloadUrl,
          message: "未能定位本地插件安装信息，请在 Orca 插件设置中更新或运行安装助手",
        };
      }

      const plugins = parseListedPlugins(listRes.stdout);
      const nonDevMatch = plugins.find(
        (p) => !p.isDev && typeof p.pluginKey === "string" && p.pluginKey.endsWith(".wallet"),
      );
      const devMatch = !nonDevMatch
        ? plugins.find(
            (p) =>
              p.isDev &&
              ((typeof p.pluginKey === "string" && p.pluginKey.endsWith(".wallet")) ||
                p.id === "wallet"),
          )
        : undefined;

      if (devMatch) {
        return {
          ok: false,
          status: "fallback",
          targetVersion: upd.version,
          message: "当前为本地开发模式插件，请在源码目录手动更新",
        };
      }

      if (!nonDevMatch || !nonDevMatch.pluginKey) {
        return {
          ok: false,
          status: "fallback",
          targetVersion: upd.version,
          fallbackUrl: safeFallbackDownloadUrl,
          message: "未能定位已安装的钱包插件，请运行 Token Matrix 安装助手完成更新",
        };
      }

      const targetKey = nonDevMatch.pluginKey;
      const sourceKind = (nonDevMatch.source?.kind ?? "").toLowerCase();
      const sourceRef = (nonDevMatch.source?.reference ?? nonDevMatch.source?.path ?? "").trim();
      const isLocalFolderInstall =
        targetKey === "local.wallet" ||
        sourceKind === "local-path" ||
        sourceKind === "local" ||
        sourceKind === "folder";

      // Cohort A & B: local-path `local.wallet`
      if (isLocalFolderInstall) {
        const currentDir = getPluginCurrentDir();
        const isManagedCurrentDir =
          targetKey === "local.wallet" &&
          (sourceKind === "local-path" || sourceKind === "local" || sourceKind === "folder") &&
          pathsPointToSameLocation(sourceRef, currentDir);

        // Cohort B: Legacy non-`current/` local.wallet — NEVER self-uninstall or overwrite old path
        if (!isManagedCurrentDir) {
          return {
            ok: false,
            status: "fallback",
            targetVersion: upd.version,
            fallbackUrl: safeFallbackDownloadUrl,
            message: "当前为旧版内置目录安装，请运行 Token Matrix 安装助手升级至独立更新通道",
          };
        }

        // Hard-pinned self-update origin check before any download
        if (apiOrigin !== getEffectiveUpdateOrigin()) {
          return {
            ok: false,
            status: "fallback",
            targetVersion: upd.version,
            fallbackUrl: safeFallbackDownloadUrl,
            message: "当前连接非官方地址，已禁用自动代码更新，请手动更新",
          };
        }

        if (!upd.bundleSha256 || !upd.signatureKeyId || !upd.signature) {
          return {
            ok: false,
            status: "fallback",
            targetVersion: upd.version,
            fallbackUrl: safeFallbackDownloadUrl,
            message: "当前未获取到有效签名更新包，请通过 Token Matrix 安装助手更新",
          };
        }

        const fallbackUrls: string[] = [];
        if (upd.bundleUrl) fallbackUrls.push(upd.bundleUrl);
        if (Array.isArray(upd.bundleUrls)) fallbackUrls.push(...upd.bundleUrls);

        let verifiedBundle;
        try {
          verifiedBundle = await downloadVerifiedBundle({
            expectedVersion: upd.version,
            expectedSha256: upd.bundleSha256,
            expectedSize: upd.bundleSize,
            signatureKeyId: upd.signatureKeyId,
            signature: upd.signature,
            fallbackUrls,
            apiOrigin,
          });
        } catch (err) {
          orca.log(`COS bundle download/verify failed: ${(err as Error).message}`);
          return {
            ok: false,
            status: "fallback",
            targetVersion: upd.version,
            fallbackUrl: safeFallbackDownloadUrl,
            message: "更新包下载或签名校验失败，请通过 Token Matrix 安装助手更新",
          };
        }

        // Defense in depth: re-check signed bundle's minOrca before touching current/
        if (verifiedBundle.minOrca) {
          const hostVer = await ensureHostOrcaVersion();
          if (hostVer && !satisfiesOrcaEngineRange(hostVer, verifiedBundle.minOrca)) {
            return {
              ok: false,
              status: "orca_upgrade_required",
              targetVersion: upd.version,
              fallbackUrl: safeFallbackDownloadUrl,
              message: `需先将 Orca 升级至 v${verifiedBundle.minOrca} 或更高版本（当前 v${hostVer}）`,
            };
          }
        }

        try {
          await stageAndSwapPluginDir(verifiedBundle);
        } catch (err) {
          orca.log(`COS atomic swap failed: ${(err as Error).message}`);
          const msg =
            (err as Error).message === "update_lock_busy"
              ? "另一进程正在更新钱包插件，请稍候重试"
              : "本地更新目录写入失败，请关闭占用后重试或运行安装助手";
          return {
            ok: false,
            status: "error",
            targetVersion: upd.version,
            fallbackUrl: safeFallbackDownloadUrl,
            message: msg,
          };
        }

        // Persist pendingUpdate BEFORE scheduling detached Orca reload so next activate()
        // can detect successful version advancement and display one-time completion toast.
        cache = {
          ...cache,
          pendingUpdate: {
            fromVersion: PLUGIN_VERSION,
            targetVersion: upd.version,
            startedAtMs: runtimeDeps.now(),
          },
        };
        await orca.storage.set(STORAGE_STATE_KEY, cache as unknown as JsonValue);

        keepUpdatingFlagForReload = true;
        runtimeDeps.scheduleDetachedReload(() => {
          runtimeDeps.spawnDetachedOrcaUpdate("local.wallet");
        }, DETACHED_RELOAD_DELAY_MS);
        scheduleAuxTimer(() => {
          if (!workerDeactivated && updatingPlugin) {
            updatingPlugin = false;
            orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);
          }
        }, APPLYING_UPDATE_FALLBACK_RESET_MS);

        return {
          ok: true,
          status: "applying",
          targetVersion: upd.version,
          message: "正在应用更新并重启插件…",
        };
      }

      // Cohort C: git / marketplace install (e.g. `jasonmao-msj.wallet`)
      const updRes = await runtimeDeps.runOrcaCliJson(["plugin", "update", targetKey, "--json"], {
        timeoutMs: 15_000,
      });
      if (updRes.ok && updRes.stdout) {
        let updateCmdOk = false;
        try {
          const parsedUpd = JSON.parse(updRes.stdout) as { ok?: boolean };
          updateCmdOk = Boolean(parsedUpd.ok);
        } catch {
          updateCmdOk = false;
        }

        if (updateCmdOk) {
          const verifyRes = await runtimeDeps.runOrcaCliJson(["plugin", "list", "--json"]);
          if (verifyRes.ok && verifyRes.stdout) {
            const postPlugins = parseListedPlugins(verifyRes.stdout);
            const postMatch = postPlugins.find((p) => !p.isDev && p.pluginKey === targetKey);
            const postVersion = typeof postMatch?.version === "string" ? postMatch.version.trim() : "";
            if (postVersion && isSemverAtLeast(postVersion, upd.version)) {
              return {
                ok: true,
                status: "updated",
                updated: true,
                targetVersion: postVersion,
                message: `已更新至 v${postVersion}`,
              };
            }
          }
        }
      }

      return {
        ok: false,
        status: "fallback",
        targetVersion: upd.version,
        fallbackUrl: safeFallbackDownloadUrl,
        message: "自动更新失败或网络超时，推荐运行 Token Matrix 安装助手切换国内加速镜像更新",
      };
    } finally {
      if (!keepUpdatingFlagForReload) {
        updatingPlugin = false;
        orca.panels.post("wallet:update", buildSummary() as unknown as JsonValue);
      }
    }
  };

  const handlePanelOpened = async (): Promise<JsonValue> => {
    const wasSteppedDown = !panelVisible && consecutiveUnchanged304 >= IDLE_STEP_DOWN_THRESHOLD;
    panelVisible = true;
    consecutiveUnchanged304 = 0;
    if (workerDeactivated || !accessToken) {
      const summary = buildSummary();
      justUpdatedVersion = null;
      return summary as unknown as JsonValue;
    }
    const nowMs = runtimeDeps.now();
    const ttlMs = Math.max(30, currentConfig().policy.overviewCacheSec || 300) * 1000;
    // Respect active 429 Retry-After / 5xx exponential backoff deadlines even when toggling visibility.
    if (
      nowMs >= nextAllowedOverviewAtMs &&
      (cache.lastOverviewAtMs === 0 || nowMs - cache.lastOverviewAtMs > ttlMs)
    ) {
      void fetchOverviewRemote(false);
    } else if (wasSteppedDown && consecutiveFailures === 0) {
      scheduleNextPoll();
    }
    const summary = buildSummary();
    justUpdatedVersion = null;
    return summary as unknown as JsonValue;
  };

  // Panel RPC handlers
  orca.panels.handle("wallet:getState", () => buildSummary() as unknown as JsonValue);
  orca.panels.handle("wallet:panelOpened", handlePanelOpened);
  orca.panels.handle("wallet:ready", handlePanelOpened);
  orca.panels.handle("wallet:panelHidden", () => {
    panelVisible = false;
    return buildSummary() as unknown as JsonValue;
  });
  orca.panels.handle("wallet:refresh", async () => {
    panelVisible = true;
    const next = await triggerManualRefresh("overview");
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
    cache = { ...cache, snoozedUntilMs: runtimeDeps.now() + SNOOZE_MS };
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
    await triggerManualRefresh(panelVisible ? "overview" : "summary");
  });
  orca.commands.register("wallet.togglePrivacy", async () => {
    cache = { ...cache, masked: !cache.masked };
    await emitCurrent(true);
  });
  orca.commands.register("wallet.signOut", async () => {
    await signOut();
  });

  orca.settings.onDidChange((change) => {
    if (workerDeactivated) return;
    if (change.key === "apiOrigin") {
      void readEffectiveApiOrigin().then((nextOrigin) => {
        if (workerDeactivated) return;
        apiOrigin = nextOrigin;
        consecutiveFailures = 0;
        pendingRetryAfterMs = null;
        nextAllowedOverviewAtMs = 0;
        consecutiveUnchanged304 = 0;
        lastManualRefreshCompletedAt = { summary: null, overview: null };
        cache = {
          ...cache,
          level: null,
          config: null,
          summaryEtag: null,
          overviewEtag: null,
          lastOverviewAtMs: 0,
        };
        void emitCurrent(true);
        if (accessToken) {
          if (panelVisible) {
            void fetchOverviewRemote(false);
          } else {
            void fetchSummaryRemote(false, { reschedulePoll: true });
          }
        }
      });
    }
  });

  // Render cached balance immediately (0ms perceived startup).
  // Never call /overview on cold startup while panel is closed; schedule jittered /summary
  // (bypassed only when a fresh installer handoff credential just arrived).
  if (workerDeactivated) return;
  maybeProbeHostVersionForUpdate(currentConfig());
  await syncStatusBar(buildSummary());
  if (workerDeactivated) return;
  if (accessToken) {
    if (claimedFreshHandoff) {
      void fetchSummaryRemote(false).finally(() => {
        if (!workerDeactivated && accessToken) scheduleNextPoll();
      });
    } else {
      schedulePollTimer(computeStartupJitterMs(runtimeDeps.rng), runScheduledSummaryPoll);
    }
  }
}
