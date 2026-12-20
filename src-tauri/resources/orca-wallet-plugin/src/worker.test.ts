import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http, { type IncomingMessage, type Server } from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { mockHost, mountWorker } from "orca/testing";
import { readInstallerHandoff } from "./handoff";
import type { CompleteCodeResult, StartAuthResult, WalletSummary } from "./types";
import * as workerMod from "./worker";

function readRequestHeaders(req: IncomingMessage): Record<string, string | undefined> {
  if ("headers" in req && req.headers && typeof req.headers === "object") {
    return req.headers as Record<string, string | undefined>;
  }
  return {};
}

function getServerPort(server: Server): number {
  const addr = server.address();
  if (!addr || typeof addr === "string") {
    throw new Error("expected TCP AddressInfo from mock server");
  }
  return addr.port;
}

interface MockResponseOverride {
  status: number;
  retryAfter?: string;
}

function startMockMatrixServer() {
  const activeToken = "tmo_mock_active_token_1234567890abcdef";
  let balanceYuan = 186.4;
  let pollSec = 300;
  let revokedCount = 0;
  let summaryCalls = 0;
  let summary304Count = 0;
  let overviewCalls = 0;
  let overview304Count = 0;
  let lastSummaryIfNoneMatch: string | null = null;
  let lastOverviewIfNoneMatch: string | null = null;
  let lastIssuedCode = "";
  let lastChallenge = "";
  let forceUnauthorized = false;
  let nextSummaryOverrides: MockResponseOverride[] = [];
  let nextOverviewOverrides: MockResponseOverride[] = [];

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url || "/", "http://127.0.0.1");
    const method = (req.method || "GET").toUpperCase();
    const chunks: string[] = [];
    req.on("data", (c) => chunks.push(typeof c === "string" ? c : new TextDecoder().decode(c)));
    req.on("end", () => {
      const bodyRaw = chunks.join("");

      if (method === "POST" && reqUrl.pathname === "/api/plugin/oauth/token") {
        const parsed = JSON.parse(bodyRaw) as {
          code?: string;
          codeVerifier?: string;
          clientId?: string;
        };
        const computed = crypto
          .createHash("sha256")
          .update(parsed.codeVerifier || "")
          .digest("base64url");
        if (
          parsed.clientId !== "orca-wallet" ||
          parsed.code !== lastIssuedCode ||
          computed !== lastChallenge
        ) {
          res.writeHead(400, { "content-type": "application/json" });
          res.end(JSON.stringify({ message: "PKCE 或授权码校验失败" }));
          return;
        }
        forceUnauthorized = false;
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            accessToken: activeToken,
            tokenType: "Bearer",
            scope: "wallet:read",
            expiresAt: new Date(Date.now() + 30 * 86400_000).toISOString(),
          }),
        );
        return;
      }

      if (method === "POST" && reqUrl.pathname === "/api/plugin/oauth/revoke") {
        revokedCount += 1;
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ revoked: true }));
        return;
      }

      const reqHeaders = readRequestHeaders(req);
      const authHeader = reqHeaders.authorization;
      if (forceUnauthorized || authHeader !== `Bearer ${activeToken}`) {
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ message: "插件授权已失效" }));
        return;
      }

      if (method === "GET" && reqUrl.pathname === "/api/plugin/wallet/summary") {
        summaryCalls += 1;
        const inm = reqHeaders?.["if-none-match"] ?? null;
        lastSummaryIfNoneMatch = inm;
        const override = nextSummaryOverrides.shift();
        if (override) {
          const headers: Record<string, string> = { "content-type": "application/json" };
          if (override.retryAfter !== undefined) {
            headers["retry-after"] = override.retryAfter;
          }
          res.writeHead(override.status, headers);
          res.end(JSON.stringify({ message: `injected ${override.status}` }));
          return;
        }
        const etag = `W/"summary-${balanceYuan}"`;
        if (inm === etag && reqUrl.searchParams.get("refresh") !== "1") {
          summary304Count += 1;
          res.writeHead(304, { etag });
          res.end();
          return;
        }
        res.writeHead(200, { "content-type": "application/json", etag });
        res.end(
          JSON.stringify({
            balanceE4: Math.round(balanceYuan * 10_000),
            balanceYuan,
            todayE4: 128_500,
            todayYuan: 12.85,
            level: balanceYuan < 1 ? "critical" : balanceYuan < 10 ? "low" : "normal",
            statusPrefix: "可用",
            pollSec,
            updatedAt: new Date().toISOString(),
          }),
        );
        return;
      }

      if (method === "GET" && reqUrl.pathname === "/api/plugin/wallet/overview") {
        overviewCalls += 1;
        const inm = reqHeaders?.["if-none-match"] ?? null;
        lastOverviewIfNoneMatch = inm;
        const override = nextOverviewOverrides.shift();
        if (override) {
          const headers: Record<string, string> = { "content-type": "application/json" };
          if (override.retryAfter !== undefined) {
            headers["retry-after"] = override.retryAfter;
          }
          res.writeHead(override.status, headers);
          res.end(JSON.stringify({ message: `injected ${override.status}` }));
          return;
        }
        const etag = `W/"overview-${balanceYuan}"`;
        if (inm === etag && reqUrl.searchParams.get("refresh") !== "1") {
          overview304Count += 1;
          res.writeHead(304, { etag });
          res.end();
          return;
        }
        const origin = `http://127.0.0.1:${getServerPort(server)}`;
        res.writeHead(200, { "content-type": "application/json", etag });
        res.end(
          JSON.stringify({
            account: { nickname: "RealUser", maskedEmail: "re***@example.com" },
            timezone: reqUrl.searchParams.get("timezone") || "Asia/Shanghai",
            balanceE4: Math.round(balanceYuan * 10_000),
            balanceYuan,
            todayE4: 128_500,
            todayYuan: 12.85,
            monthE4: 1_423_000,
            monthYuan: 142.3,
            dailyAvgE4: 128_500,
            dailyAvgYuan: 12.85,
            estDays: Math.floor(balanceYuan / 12.85),
            level: balanceYuan < 1 ? "critical" : balanceYuan < 10 ? "low" : "normal",
            models: [
              { id: "claude-opus-4-6", name: "Claude Opus 4.6", family: "claude", spentE4: 582_000, spentYuan: 58.2, sharePct: 65 },
              { id: "gpt-5.4-codex", name: "GPT-5.4 Codex", family: "gpt", spentE4: 314_000, spentYuan: 31.4, sharePct: 35 },
            ],
            config: {
              version: "cfg-test",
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
                inviteUrl: `${origin}/?ref=TMREAL`,
              },
              policy: {
                summaryPollSec: pollSec,
                overviewCacheSec: 300,
                lowBalanceYuan: 10,
                criticalBalanceYuan: 1,
              },
              update: {
                version: "1.2.0",
                summary: "新增性能优化",
              },
            },
            updatedAt: new Date().toISOString(),
          }),
        );
        return;
      }

      res.writeHead(404);
      res.end("Not Found");
    });
  });

  return {
    token: activeToken,
    async listen(): Promise<string> {
      await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
      return `http://127.0.0.1:${getServerPort(server)}`;
    },
    issueCode(challenge: string): string {
      lastChallenge = challenge;
      lastIssuedCode = `tm_oa_${crypto.randomBytes(16).toString("base64url")}`;
      return lastIssuedCode;
    },
    setBalance(v: number) {
      balanceYuan = v;
    },
    setPollSec(v: number) {
      pollSec = v;
    },
    setUnauthorized(v: boolean) {
      forceUnauthorized = v;
    },
    queueSummaryOverrides(...items: MockResponseOverride[]) {
      nextSummaryOverrides.push(...items);
    },
    queueOverviewOverrides(...items: MockResponseOverride[]) {
      nextOverviewOverrides.push(...items);
    },
    getStats() {
      return {
        revokedCount,
        summaryCalls,
        summary304Count,
        overviewCalls,
        overview304Count,
        lastSummaryIfNoneMatch,
        lastOverviewIfNoneMatch,
      };
    },
    close() {
      server.close();
    },
  };
}

interface ScheduledTimerEntry {
  id: number;
  fn: () => void;
  delayMs: number;
  cancelled: boolean;
}

function createFakeScheduler(initialNowMs = 1_760_000_000_000, initialRng = 0.5) {
  let nowMs = initialNowMs;
  let rngFn: () => number = () => initialRng;
  let nextId = 1;
  const activeTimers = new Map<number, ScheduledTimerEntry>();
  const scheduledDelays: number[] = [];
  const spinnerIntervals: number[] = [];

  const overrides: workerMod.WorkerRuntimeOverrides = {
    now: () => nowMs,
    rng: () => rngFn(),
    setPollTimeout: (fn, delayMs) => {
      const id = nextId++;
      scheduledDelays.push(delayMs);
      activeTimers.set(id, { id, fn, delayMs, cancelled: false });
      return id;
    },
    clearPollTimeout: (handle) => {
      const entry = activeTimers.get(handle as number);
      if (entry) {
        entry.cancelled = true;
        activeTimers.delete(entry.id);
      }
    },
    setSpinnerInterval: (_fn, intervalMs) => {
      spinnerIntervals.push(intervalMs);
      return nextId++;
    },
    clearSpinnerInterval: () => {},
  };

  return {
    overrides,
    get nowMs() {
      return nowMs;
    },
    advance(ms: number) {
      nowMs += ms;
    },
    setRng(fn: () => number) {
      rngFn = fn;
    },
    scheduledDelays,
    spinnerIntervals,
    activeTimerCount() {
      return activeTimers.size;
    },
    lastDelay(): number | undefined {
      return scheduledDelays[scheduledDelays.length - 1];
    },
    fireActiveTimer(options: { advanceNow?: boolean } = {}): number {
      const entries = [...activeTimers.values()];
      assert.equal(entries.length, 1, `expected exactly 1 active poll timer, got ${entries.length}`);
      const timer = entries[0]!;
      activeTimers.delete(timer.id);
      if (options.advanceNow !== false) {
        nowMs += timer.delayMs;
      }
      timer.fn();
      return timer.delayMs;
    },
  };
}

async function waitFor(predicate: () => boolean, label: string, timeoutMs = 2_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for: ${label}`);
    }
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
}

test("pure formatters, semver comparison, domain allowlist, and balance thresholds", () => {
  assert.equal(workerMod.formatStatusBalance(186.4), "¥186");
  assert.equal(workerMod.formatStatusBalance(9.99), "¥9.99");
  assert.equal(workerMod.formatStatusBalance(0.42), "¥0.42");
  assert.equal(workerMod.formatAccountLabel("Alice", "alice@example.com"), "Alice（al***@example.com）");

  assert.equal(workerMod.isNewerSemver("1.1.0", "1.0.0"), true);
  assert.equal(workerMod.isNewerSemver("1.0.0", "1.0.0"), false);
  assert.equal(workerMod.isNewerSemver("0.9.9", "1.0.0"), false);

  assert.equal(workerMod.isAllowedExternalUrl("https://www.token-matrix.com/console/wallet"), true);
  assert.equal(workerMod.isAllowedExternalUrl("https://evil.example.com/phish"), false);
  assert.equal(workerMod.isAllowedExternalUrl("javascript:alert(1)"), false);

  const policy = { summaryPollSec: 300, overviewCacheSec: 300, lowBalanceYuan: 10, criticalBalanceYuan: 1 };
  assert.equal(workerMod.resolveBalanceLevel(186.4, policy), "normal");
  assert.equal(workerMod.resolveBalanceLevel(6.8, policy), "low");
  assert.equal(workerMod.resolveBalanceLevel(0.42, policy), "critical");
});

test("normalizeRemoteConfig deep-merges partial server config and blocks phishing URLs", () => {
  const normalized = workerMod.normalizeRemoteConfig(
    {
      links: {
        walletUrl: "https://evil.example.com/steal",
        usageUrl: "https://www.token-matrix.com/console/usage?tab=detail",
      },
      invite: {
        inviteUrl: "javascript:alert(1)",
      },
      policy: { lowBalanceYuan: 20 },
    },
    "https://www.token-matrix.com",
  );
  assert.equal(normalized.links.walletUrl, "https://www.token-matrix.com/console/wallet");
  assert.equal(normalized.links.usageUrl, "https://www.token-matrix.com/console/usage?tab=detail");
  assert.equal(normalized.invite.inviteUrl, "https://www.token-matrix.com/console/wallet?p=invite");
  assert.equal(normalized.policy.lowBalanceYuan, 20);
  assert.equal(normalized.policy.summaryPollSec, 300);
  assert.ok(Array.isArray(normalized.invite.perks) && normalized.invite.perks.length > 0);
});

test("zero-login installer handoff retains valid file until keychain cleanup runs, deletes invalid immediately", () => {
  const tmpFile = path.join(os.tmpdir(), `tm-handoff-${crypto.randomBytes(6).toString("hex")}.json`);
  fs.writeFileSync(
    tmpFile,
    JSON.stringify({
      accessToken: "tmo_handoff_valid_token_1234567890",
      apiOrigin: "https://www.token-matrix.com",
      expiresAt: new Date(Date.now() + 3600_000).toISOString(),
    }),
    { encoding: "utf8", mode: 0o600 },
  );

  const pending = readInstallerHandoff(tmpFile);
  assert.equal(pending?.payload.accessToken, "tmo_handoff_valid_token_1234567890");
  assert.equal(fs.existsSync(tmpFile), true, "valid handoff file stays until secrets.set succeeds");
  pending?.cleanup();
  assert.equal(fs.existsSync(tmpFile), false, "cleanup deletes handoff file after secret stored");
  assert.equal(readInstallerHandoff(tmpFile), null);
});

test("real HTTP OAuth PKCE loopback, 304 caching, low-balance tones, 401 expiry, and signOut", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();
  const scheduler = createFakeScheduler();
  workerMod.setWorkerRuntimeForTest(scheduler.overrides);
  const worker = await mountWorker(workerMod, {
    host: mockHost({ settings: { apiOrigin: origin } }),
  });

  try {
    // Initially signed out -> status bar shows 未登录, refresh hidden
    const initial = (await worker.request("wallet:getState")) as unknown as WalletSummary;
    assert.equal(initial.authStatus, "signed_out");
    assert.equal(initial.pluginVersion, "1.1.0");

    // Start Scheme A browser OAuth -> clean authorize URL with PKCE challenge & loopback redirect_uri
    const started = (await worker.request("wallet:startBrowserAuth")) as unknown as StartAuthResult;
    assert.equal(started.ok, true);
    const authUrl = new URL(started.authorizeUrl!);
    assert.equal(authUrl.pathname, "/auth/plugin-authorize");
    const challenge = authUrl.searchParams.get("code_challenge")!;
    const state = authUrl.searchParams.get("state")!;
    const redirectUri = authUrl.searchParams.get("redirect_uri")!;
    assert.ok(challenge && state && redirectUri.endsWith("/oauth-callback"));

    // Issue one-time code from mock server and POST to plugin's loopback /oauth-callback
    const code = mock.issueCode(challenge);
    const cbPost = await fetch(redirectUri, {
      method: "POST",
      redirect: "manual",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({ state, code, delivery: "auto" }),
    });
    assert.equal(cbPost.status, 303);
    assert.equal(cbPost.headers.get("location"), "/oauth-callback");

    const signedIn = (await worker.request("wallet:getState")) as unknown as WalletSummary;
    assert.equal(signedIn.authStatus, "signed_in");
    assert.equal(signedIn.account.nickname, "RealUser");
    assert.equal(signedIn.balanceYuan, 186.4);
    assert.equal(signedIn.models.length, 2);
    assert.equal(signedIn.updateVisible, true, "remote v1.2.0 > v1.1.0 should surface update notice");

    // Concurrent wallet:refresh calls settle with refreshing === false and update low-balance tone
    mock.setBalance(6.8);
    const [low, low2] = (await Promise.all([
      worker.request("wallet:refresh"),
      worker.request("wallet:refresh"),
    ])) as unknown as [WalletSummary, WalletSummary];
    assert.equal(low.level, "low");
    assert.equal(low.refreshing, false);
    assert.equal(low2.refreshing, false);
    const sbCalls = worker.host.callsOf("statusBar.update") as Array<{
      id?: string;
      text?: string;
      tone?: string;
    }>;
    const latestBal = [...sbCalls].reverse().find((c) => c.id === "tm-balance");
    assert.equal(latestBal?.text, "⠶ 可用 ¥6.80");
    assert.equal(latestBal?.tone, "warning");

    // Advance past 5s manual refresh cooldown so 401 expiry hits server
    scheduler.advance(5_100);
    mock.setUnauthorized(true);
    const expired = (await worker.request("wallet:refresh")) as unknown as WalletSummary;
    assert.equal(expired.authStatus, "signed_out");

    // Manual code paste fallback flow + signOut command revokes token
    const started2 = (await worker.request("wallet:startBrowserAuth")) as unknown as StartAuthResult;
    const challenge2 = new URL(started2.authorizeUrl!).searchParams.get("code_challenge")!;
    const manualCode = mock.issueCode(challenge2);
    const badManual = (await worker.request("wallet:completeManualCode", {
      code: "tm_oa_wrong",
    })) as unknown as CompleteCodeResult;
    assert.equal(badManual.ok, false);

    const okManual = (await worker.request("wallet:completeManualCode", {
      code: manualCode,
    })) as unknown as CompleteCodeResult;
    assert.equal(okManual.ok, true);

    await worker.command("wallet.signOut");
    const afterOut = (await worker.request("wallet:getState")) as unknown as WalletSummary;
    assert.equal(afterOut.authStatus, "signed_out");
    assert.ok(mock.getStats().revokedCount >= 1);
    assert.deepEqual(worker.refusals, []);
  } finally {
    await worker.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});

test("poll delay jitter spread across 20 samples, Retry-After parsing, and sleep-wake drift math", () => {
  const samples: number[] = [];
  for (let i = 0; i < 20; i++) {
    const delay = workerMod.computePollDelayMs(300, { rng: () => i / 19 });
    assert.ok(delay >= 255_000 && delay <= 345_000, `delay ${delay} out of ±15% range`);
    samples.push(delay);
  }
  assert.ok(new Set(samples).size > 1, "20 poll delay samples must exhibit jitter spread");
  assert.equal(samples[0], 255_000);
  assert.equal(samples[19], 345_000);

  // Startup jitter range [1500, 15000]
  const startupSamples = Array.from({ length: 20 }, (_, i) =>
    workerMod.computeStartupJitterMs(() => i / 19),
  );
  assert.equal(startupSamples[0], 1_500);
  assert.equal(startupSamples[19], 15_000);
  assert.ok(new Set(startupSamples).size > 1);

  // Retry-After delta-seconds and HTTP-date parsing with [5s, 1800s] clamping
  const baseNow = 1_760_000_000_000;
  assert.equal(workerMod.parseRetryAfterMs("45", baseNow), 45_000);
  assert.equal(workerMod.parseRetryAfterMs("1", baseNow), 5_000);
  assert.equal(workerMod.parseRetryAfterMs("0", baseNow), 5_000);
  assert.equal(workerMod.parseRetryAfterMs("9999", baseNow), 1_800_000);
  assert.equal(workerMod.parseRetryAfterMs(new Date(baseNow + 90_000).toUTCString(), baseNow), 90_000);
  assert.equal(workerMod.parseRetryAfterMs(new Date(baseNow - 10_000).toUTCString(), baseNow), 5_000);
  assert.equal(workerMod.parseRetryAfterMs("not-a-date", baseNow), null);
  assert.equal(workerMod.parseRetryAfterMs(null, baseNow), null);

  // Sleep-wake drift threshold (> 60s) and recovery defer range [3s, 30s]
  assert.equal(workerMod.isSleepWakeDrift(100_000, 160_000), false);
  assert.equal(workerMod.isSleepWakeDrift(100_000, 160_001), true);
  assert.equal(workerMod.computeSleepWakeDeferMs(() => 0), 3_000);
  assert.equal(workerMod.computeSleepWakeDeferMs(() => 1), 30_000);
});

test("cold startup renders cached state without calling /overview, jitters /summary, while fresh handoff fetches /summary immediately", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();

  // Case 1: Cached token on cold startup -> 0ms cached render, no /overview, jittered /summary
  const scheduler1 = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler1.overrides);
  const worker1 = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
      storage: {
        "wallet.cache.v1": {
          account: { nickname: "CachedUser", maskedEmail: "ca***@example.com" },
          balanceYuan: 88.5,
          todayYuan: 4.2,
          monthYuan: 40.0,
          dailyAvgYuan: 4.0,
          estDays: 22,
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
        },
      },
    }),
  });

  try {
    // Immediate 0ms status bar render from local cache, zero remote calls on activate
    const sbCalls = worker1.host.callsOf("statusBar.update") as Array<{ id?: string; text?: string }>;
    const initialBal = sbCalls.find((c) => c.id === "tm-balance");
    assert.equal(initialBal?.text, "⠶ 可用 ¥88");
    assert.equal(mock.getStats().overviewCalls, 0, "cold startup must never call /overview");
    assert.equal(mock.getStats().summaryCalls, 0, "cold startup must defer initial /summary with jitter");
    assert.equal(scheduler1.scheduledDelays.length, 1);
    const startupDelay = scheduler1.scheduledDelays[0]!;
    assert.ok(
      startupDelay >= 1_500 && startupDelay <= 15_000,
      `startup jitter ${startupDelay}ms should be within [1500, 15000]`,
    );

    // Firing initial jittered timer calls only /summary (still 0 /overview)
    scheduler1.fireActiveTimer();
    await waitFor(() => scheduler1.scheduledDelays.length >= 2, "post-startup summary poll scheduled");
    assert.equal(mock.getStats().summaryCalls, 1);
    assert.equal(mock.getStats().overviewCalls, 0);

    // Opening sidebar panel via wallet:ready lazily triggers /overview
    await worker1.request("wallet:ready");
    await waitFor(() => mock.getStats().overviewCalls === 1, "wallet:ready fetches /overview");
    assert.deepEqual(worker1.refusals, []);
  } finally {
    await worker1.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
  }

  // Case 2: Fresh installer handoff bypasses startup jitter and fetches /summary immediately (still no /overview)
  const tmpFile = path.join(os.tmpdir(), `tm-handoff-live-${crypto.randomBytes(6).toString("hex")}.json`);
  const prevEnv = process.env.TOKEN_MATRIX_WALLET_HANDOFF_PATH;
  fs.writeFileSync(
    tmpFile,
    JSON.stringify({
      accessToken: mock.token,
      apiOrigin: origin,
      expiresAt: new Date(Date.now() + 3_600_000).toISOString(),
    }),
    { encoding: "utf8", mode: 0o600 },
  );
  process.env.TOKEN_MATRIX_WALLET_HANDOFF_PATH = tmpFile;

  const scheduler2 = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler2.overrides);
  const worker2 = await mountWorker(workerMod, {
    host: mockHost({ settings: { apiOrigin: origin } }),
  });

  try {
    await waitFor(
      () => mock.getStats().summaryCalls === 2 && scheduler2.scheduledDelays.length >= 1,
      "fresh handoff immediately fetches /summary and schedules follow-up poll",
    );
    assert.equal(fs.existsSync(tmpFile), false, "handoff file deleted after secrets.set");
    assert.equal(mock.getStats().overviewCalls, 1, "fresh handoff must not call /overview while panel closed");
    const state = (await worker2.request("wallet:getState")) as unknown as WalletSummary;
    assert.equal(state.authStatus, "signed_in");
    assert.equal(state.balanceYuan, 186.4);
    assert.deepEqual(worker2.refusals, []);
  } finally {
    await worker2.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    if (prevEnv === undefined) {
      delete process.env.TOKEN_MATRIX_WALLET_HANDOFF_PATH;
    } else {
      process.env.TOKEN_MATRIX_WALLET_HANDOFF_PATH = prevEnv;
    }
    if (fs.existsSync(tmpFile)) fs.unlinkSync(tmpFile);
    mock.close();
  }
});

test("HTTP 429 honors Retry-After (delta & HTTP-date) and HTTP 503 doubles backoff up to 1800s cap, resetting on 200/304", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();
  const scheduler = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler.overrides);

  const worker = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
    }),
  });

  try {
    // 1) HTTP 429 with delta-seconds Retry-After: 45 (+0..15% positive jitter with rng=0.5 -> +7.5% = 48375ms)
    mock.queueSummaryOverrides({ status: 429, retryAfter: "45" });
    let count = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer();
    await waitFor(() => scheduler.scheduledDelays.length > count, "429 delta Retry-After scheduled");
    assert.equal(scheduler.lastDelay(), Math.round(45_000 * (1 + 0.5 * 0.15)));

    // 2) HTTP 429 with HTTP-date Retry-After (1s-resolution RFC HTTP-date ~60s ahead)
    const fireNow = scheduler.nowMs + 48_375;
    const futureDate = new Date(fireNow + 60_000).toUTCString();
    const expectedDeltaMs = Date.parse(futureDate) - fireNow;
    mock.queueSummaryOverrides({ status: 429, retryAfter: futureDate });
    count = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer();
    await waitFor(() => scheduler.scheduledDelays.length > count, "429 HTTP-date Retry-After scheduled");
    assert.equal(scheduler.lastDelay(), Math.round(expectedDeltaMs * (1 + 0.5 * 0.15)));

    // Reset failures via 200 OK first so 503 sequence starts cleanly from failure=1
    count = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer();
    await waitFor(() => scheduler.scheduledDelays.length > count, "200 OK resets failure backoff");
    assert.equal(scheduler.lastDelay(), 300_000);

    // 3) HTTP 503 exponential backoff: 300*2^1=600s -> 300*2^2=1200s -> 1800s cap -> 1800s cap
    mock.queueSummaryOverrides(
      { status: 503 },
      { status: 503 },
      { status: 503 },
      { status: 503 },
    );
    const expectedBackoffs = [600_000, 1_200_000, 1_800_000, 1_800_000];
    for (const expected of expectedBackoffs) {
      count = scheduler.scheduledDelays.length;
      scheduler.fireActiveTimer();
      await waitFor(() => scheduler.scheduledDelays.length > count, `503 backoff ${expected}ms`);
      assert.equal(scheduler.lastDelay(), expected);
    }

    // 4) Subsequent 304 immediately resets consecutiveFailures back to base 300s
    count = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer();
    await waitFor(() => scheduler.scheduledDelays.length > count, "304 resets failure backoff");
    assert.equal(mock.getStats().summary304Count, 1);
    assert.equal(scheduler.lastDelay(), 300_000);
    assert.deepEqual(worker.refusals, []);
  } finally {
    await worker.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});

test("consecutive 304s while panel hidden step interval 300s -> 600s -> 900s, resetting on panel open and balance change", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();
  const scheduler = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler.overrides);

  const worker = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
      storage: {
        "wallet.cache.v1": {
          account: { nickname: "IdleUser", maskedEmail: "id***@example.com" },
          balanceYuan: 186.4,
          todayYuan: 12.85,
          monthYuan: 142.3,
          dailyAvgYuan: 12.85,
          estDays: 14,
          models: [],
          config: null,
          handoffApiOrigin: null,
          summaryEtag: 'W/"summary-186.4"',
          overviewEtag: 'W/"overview-186.4"',
          masked: false,
          ignoredUpdateVersion: null,
          snoozedUntilMs: 0,
          lastOverviewAtMs: 1_760_000_000_000,
          lastAlertLevel: "normal",
        },
      },
    }),
  });

  try {
    // 7 consecutive 304s while panel hidden:
    // #1 -> 300s, #2 -> 300s, #3 -> 600s, #4 -> 600s, #5 -> 600s, #6 -> 900s, #7 -> 900s (cap)
    const expectedDelays = [
      300_000,
      300_000,
      600_000,
      600_000,
      600_000,
      900_000,
      900_000,
    ];
    for (const expected of expectedDelays) {
      const count = scheduler.scheduledDelays.length;
      scheduler.fireActiveTimer();
      await waitFor(() => scheduler.scheduledDelays.length > count, `idle 304 step ${expected}ms`);
      assert.equal(scheduler.lastDelay(), expected);
    }
    assert.equal(mock.getStats().summary304Count, 7);

    // Opening panel immediately resets poll interval back to 300s
    const beforeOpen = scheduler.scheduledDelays.length;
    await worker.request("wallet:panelOpened");
    await waitFor(() => scheduler.scheduledDelays.length > beforeOpen, "panel open resets poll interval");
    assert.equal(scheduler.lastDelay(), 300_000);

    // Hide panel again -> 3 consecutive 304s step up to 600s -> balance change (200) resets to 300s
    await worker.request("wallet:panelHidden");
    for (const expected of [300_000, 300_000, 600_000]) {
      const count = scheduler.scheduledDelays.length;
      scheduler.fireActiveTimer();
      await waitFor(() => scheduler.scheduledDelays.length > count, `re-hidden 304 ${expected}ms`);
      assert.equal(scheduler.lastDelay(), expected);
    }

    mock.setBalance(175.2);
    const beforeChange = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer();
    await waitFor(() => scheduler.scheduledDelays.length > beforeChange, "200 balance change resets poll");
    assert.equal(scheduler.lastDelay(), 300_000);
    assert.deepEqual(worker.refusals, []);
  } finally {
    await worker.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});

test("sleep/wake drift > 60s defers poll by random 3s..30s before fetching", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();
  const scheduler = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler.overrides);

  const worker = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
    }),
  });

  try {
    const initialDelay = scheduler.lastDelay()!;
    // Simulate machine sleeping 65s past scheduled wake time
    scheduler.advance(initialDelay + 65_000);
    const countBeforeWake = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer({ advanceNow: false });

    assert.equal(mock.getStats().summaryCalls, 0, "must defer fetch on >60s sleep-wake drift");
    assert.equal(scheduler.scheduledDelays.length, countBeforeWake + 1);
    const deferMs = scheduler.lastDelay()!;
    assert.ok(deferMs >= 3_000 && deferMs <= 30_000, `defer ${deferMs}ms must be in [3000, 30000]`);

    // Firing the deferred timer on time executes /summary normally
    const countBeforeDeferFire = scheduler.scheduledDelays.length;
    scheduler.fireActiveTimer();
    await waitFor(() => scheduler.scheduledDelays.length > countBeforeDeferFire, "deferred summary runs");
    assert.equal(mock.getStats().summaryCalls, 1);
    assert.deepEqual(worker.refusals, []);
  } finally {
    await worker.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});

test("summaryEtag and overviewEtag persist across worker restart and send If-None-Match", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();

  const scheduler1 = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler1.overrides);
  const worker1 = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
    }),
  });

  let persistedStorage: Record<string, unknown>;
  try {
    // 1) Initial /summary populates summaryEtag in storage
    const c1 = scheduler1.scheduledDelays.length;
    scheduler1.fireActiveTimer();
    await waitFor(() => scheduler1.scheduledDelays.length > c1, "worker1 initial summary");
    assert.equal(mock.getStats().summaryCalls, 1);

    // 2) Opening panel populates overviewEtag in storage
    await worker1.request("wallet:panelOpened");
    await waitFor(() => {
      const st = worker1.host.data().storage["wallet.cache.v1"] as { overviewEtag?: string } | undefined;
      return Boolean(st?.overviewEtag);
    }, "worker1 overviewEtag persisted");

    persistedStorage = JSON.parse(JSON.stringify(worker1.host.data().storage)) as Record<string, unknown>;
    const savedCache = persistedStorage["wallet.cache.v1"] as {
      summaryEtag?: string;
      overviewEtag?: string;
    };
    assert.equal(savedCache.summaryEtag, 'W/"summary-186.4"');
    assert.equal(savedCache.overviewEtag, 'W/"overview-186.4"');
    assert.deepEqual(worker1.refusals, []);
  } finally {
    await worker1.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
  }

  // 3) Restart worker with persisted storage -> first /summary and /overview both send If-None-Match & hit 304
  const scheduler2 = createFakeScheduler(1_760_000_400_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler2.overrides);
  const worker2 = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
      storage: persistedStorage as Record<string, never>,
    }),
  });

  try {
    const c2 = scheduler2.scheduledDelays.length;
    scheduler2.fireActiveTimer();
    await waitFor(() => scheduler2.scheduledDelays.length > c2, "worker2 summary 304");
    assert.equal(mock.getStats().lastSummaryIfNoneMatch, 'W/"summary-186.4"');
    assert.equal(mock.getStats().summary304Count, 1);

    await worker2.request("wallet:panelOpened");
    await waitFor(() => mock.getStats().overview304Count === 1, "worker2 overview 304");
    assert.equal(mock.getStats().lastOverviewIfNoneMatch, 'W/"overview-186.4"');
    assert.deepEqual(worker2.refusals, []);
  } finally {
    await worker2.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});

test("manual refresh debounces within 5s cooldown per scope and spinner IPC runs at 200ms cadence", async () => {
  const mock = startMockMatrixServer();
  const origin = await mock.listen();
  const scheduler = createFakeScheduler(1_760_000_000_000, 0.5);
  workerMod.setWorkerRuntimeForTest(scheduler.overrides);

  const worker = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
    }),
  });

  try {
    // Panel refresh (overview scope) hits server and uses 200ms spinner interval
    const r1 = (await worker.request("wallet:refresh")) as unknown as WalletSummary;
    assert.equal(r1.refreshing, false);
    assert.equal(r1.lastError, null);
    assert.equal(mock.getStats().overviewCalls, 1);
    assert.ok(scheduler.spinnerIntervals.length >= 1);
    assert.ok(
      scheduler.spinnerIntervals.every((ms) => ms === 200),
      `expected all spinner intervals to be 200ms, got ${JSON.stringify(scheduler.spinnerIntervals)}`,
    );

    // Repeated click within 5s returns current state cleanly without hitting ?refresh=1
    scheduler.advance(2_000);
    const r2 = (await worker.request("wallet:refresh")) as unknown as WalletSummary;
    assert.equal(r2.refreshing, false);
    assert.equal(r2.lastError, null);
    assert.equal(mock.getStats().overviewCalls, 1);

    // After 5s cooldown passes, next manual refresh hits server
    scheduler.advance(3_500);
    await worker.request("wallet:refresh");
    assert.equal(mock.getStats().overviewCalls, 2);

    // Hidden panel status-bar refresh uses lightweight summary scope with independent 5s cooldown
    await worker.request("wallet:panelHidden");
    await worker.command("wallet.refresh");
    assert.equal(mock.getStats().summaryCalls, 1);
    assert.equal(mock.getStats().overviewCalls, 2);

    scheduler.advance(1_500);
    await worker.command("wallet.refresh");
    assert.equal(mock.getStats().summaryCalls, 1, "summary manual refresh debounced within 5s");

    scheduler.advance(4_000);
    await worker.command("wallet.refresh");
    assert.equal(mock.getStats().summaryCalls, 2, "summary manual refresh allowed after 5s");
    assert.deepEqual(worker.refusals, []);
  } finally {
    await worker.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});

test("handlePanelOpened respects 429 Retry-After backoff and rejects negative Retry-After values", async () => {
  assert.equal(workerMod.parseRetryAfterMs("-10"), null);

  const mock = startMockMatrixServer();
  const origin = await mock.listen();
  mock.queueOverviewOverrides({ status: 429, retryAfter: "120" });
  const scheduler = createFakeScheduler(1_760_000_000_000, 0.0);
  workerMod.setWorkerRuntimeForTest(scheduler.overrides);

  const worker = await mountWorker(workerMod, {
    host: mockHost({
      settings: { apiOrigin: origin },
      secrets: { "wallet.readToken": mock.token },
    }),
  });

  try {
    const delaysBefore = scheduler.scheduledDelays.length;
    await worker.request("wallet:panelOpened");
    await waitFor(() => mock.getStats().overviewCalls === 1, "initial overview 429 call");
    await waitFor(
      () => scheduler.scheduledDelays.length > delaysBefore,
      "429 backoff poll scheduled",
    );
    const after429 = (await worker.request("wallet:getState")) as unknown as WalletSummary;
    assert.ok((after429.lastError ?? "").includes("频繁"), "expected 429 notice in state");

    // Toggling visibility repeatedly during the 120s Retry-After window must NOT hammer /overview.
    scheduler.advance(30_000);
    await worker.request("wallet:panelHidden");
    await worker.request("wallet:panelOpened");
    assert.equal(mock.getStats().overviewCalls, 1, "panelOpened must honor 429 Retry-After deadline");

    // Once past Retry-After deadline, panelOpened resumes normal fetch.
    scheduler.advance(100_000);
    await worker.request("wallet:panelOpened");
    await waitFor(() => mock.getStats().overviewCalls === 2, "overview resumes after Retry-After");
    assert.deepEqual(worker.refusals, []);
  } finally {
    await worker.deactivate();
    workerMod.setWorkerRuntimeForTest(null);
    mock.close();
  }
});
