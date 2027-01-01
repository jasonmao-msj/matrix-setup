import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import zlib from "node:zlib";

const VALID_GATEWAY_BEHAVIORS = new Set([
  "doctor_noop_lie_success",
  "doctor_heal_claude_config",
  "doctor_heal_claude_binary_re_resolve",
  "codex_401_fallback_claude",
  "hang_timeout",
  "probe_ok",
  "agy_upstream_tool_schema_error",
]);

const DOCTOR_FORCE_BEHAVIORS = new Set([
  "doctor_noop_lie_success",
  "doctor_heal_claude_config",
  "doctor_heal_claude_binary_re_resolve",
  "codex_401_fallback_claude",
  "hang_timeout",
]);

const MOCK_AGY_UPSTREAM_SCHEMA_ERR_TEXT =
  '[WARN] agent executor error: building toolbox: tool "mcp_ctx_run_command" advertises an invalid parameter schema: "schema://tool-parameters.json#" is not valid against metaschema: jsonschema validation failed - at \'/required\': items at 1 and 3 are equal';

function isPlainObject(val) {
  return typeof val === "object" && val !== null && !Array.isArray(val);
}

function extractRequestedModel(pathname, parsedBody) {
  if (typeof parsedBody?.model === "string" && parsedBody.model.trim()) {
    return parsedBody.model.trim();
  }
  const m = pathname.match(/^\/v1beta\/models\/([^:/?]+)/);
  if (m && m[1]) {
    return decodeURIComponent(m[1]).trim();
  }
  return "";
}

const VALID_ACCOUNT_PROFILES = new Set([
  "full",
  "partial",
  "no-gpt",
  "no-balance",
  "fresh-subsidy",
  "subscription-only",
]);

const VALID_DOWNLOAD_MODES = new Set([
  "cos_timeout_fallback_upstream",
  "corrupt_sha256",
  "range_resume",
  "cos_head_blocked_and_stream_drop",
]);

function selectModelsForAccountProfile(accountProfile = "full") {
  if (accountProfile === "partial") {
    return MOCK_MODELS_CATALOG.filter(
      (m) =>
        m.family !== "gemini" &&
        m.family !== "grok" &&
        m.id !== "claude-fable-5-2" &&
        m.id !== "claude-opus-5-5"
    );
  }
  if (accountProfile === "no-gpt") {
    return MOCK_MODELS_CATALOG.filter((m) => m.family !== "gpt");
  }
  return MOCK_MODELS_CATALOG;
}

function extractBearerOrMockKey(headers) {
  const auth = headers?.authorization || headers?.["x-api-key"] || "";
  const raw = Array.isArray(auth) ? auth[0] || "" : String(auth || "");
  const m = raw.match(/^Bearer\s+(.+)$/i);
  const token = (m ? m[1] : raw).trim();
  return token || "sk-tm-mock-local-gateway-000000";
}

function healClaudeSettingsOnDisk(ctx, gatewayUrl, activeModels, headers) {
  const claudeDir = path.join(ctx.homeDir, ".claude");
  const settingsPath = path.join(claudeDir, "settings.json");
  fs.mkdirSync(claudeDir, { recursive: true });

  let preservedTheme = undefined;
  try {
    const st = fs.lstatSync(settingsPath);
    if (st.isDirectory() || st.isSymbolicLink()) {
      fs.rmSync(settingsPath, { recursive: true, force: true });
    } else if (st.isFile()) {
      try {
        fs.chmodSync(settingsPath, 0o644);
      } catch {
        // ignore
      }
      const prev = JSON.parse(fs.readFileSync(settingsPath, "utf8").replace(/^\uFEFF/, ""));
      if (typeof prev?.theme === "string") {
        preservedTheme = prev.theme;
      }
    }
  } catch {
    // target absent or unreadable; recreate cleanly
  }

  const claudeIds = new Set(
    (activeModels || []).filter((m) => m.family === "claude").map((m) => m.id)
  );
  const env = {
    ANTHROPIC_AUTH_TOKEN: extractBearerOrMockKey(headers),
    ANTHROPIC_BASE_URL: gatewayUrl,
    CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY: "1",
  };
  if (claudeIds.has("claude-fable-5-2")) {
    env.ANTHROPIC_DEFAULT_FABLE_MODEL = "claude-fable-5-2";
  }
  if (claudeIds.has("claude-opus-5-5")) {
    env.ANTHROPIC_DEFAULT_OPUS_MODEL = "claude-opus-5-5";
  }
  if (claudeIds.has("claude-sonnet-5-5")) {
    env.ANTHROPIC_DEFAULT_SONNET_MODEL = "claude-sonnet-5-5";
  }
  if (claudeIds.has("claude-haiku-5-5")) {
    env.ANTHROPIC_DEFAULT_HAIKU_MODEL = "claude-haiku-5-5";
  }

  const cleanDoc = {
    ...(preservedTheme ? { theme: preservedTheme } : {}),
    env,
  };
  fs.writeFileSync(settingsPath, `${JSON.stringify(cleanDoc, null, 2)}\n`, "utf8");
}

export function resetMockGatewayTelemetry(mockGateway) {
  const st = mockGateway?.state;
  if (!st) return;
  st.requests = [];
  st.probeRequests = [];
  st.probeWindowOpened = false;
  st.probeWindowClosed = false;
  st.probeWindowStartCount = 0;
  st.probeWindowExtendCount = 0;
  st.probeWindowFinishCount = 0;
  st.lastProbeNonce = null;
  st.doctorCalls = 0;
  st.doctorImageHits = 0;
  st.engineSequence = [];
  st.reports = [];
  st.feedbacks = [];
  st.downloadsCheckCount = 0;
  st.balanceCheckCount = 0;
  st.pluginTokenExchanges = [];
  st.walletLatestChecks = 0;
  st.walletBundleHits = [];
}

function appendLoopbackNoProxy(existingValue) {
  const entries = String(existingValue || "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  for (const host of ["127.0.0.1", "localhost", "::1"]) {
    if (!entries.some((e) => e.toLowerCase() === host)) {
      entries.push(host);
    }
  }
  return entries.join(",");
}

const MOCK_MODELS_CATALOG = [
  {
    id: "gpt-6.3-astra",
    object: "model",
    created: 1796000000,
    family: "gpt",
    tools: ["Codex CLI"],
    capabilities: ["tools"],
  },
  {
    id: "gpt-6.2-sol",
    object: "model",
    created: 1795000000,
    family: "gpt",
    tools: ["Codex CLI"],
    capabilities: ["tools"],
  },
  {
    id: "claude-fable-5-2",
    object: "model",
    created: 1796000000,
    family: "claude",
    tools: ["Claude Code"],
    capabilities: ["tools"],
  },
  {
    id: "claude-opus-5-5",
    object: "model",
    created: 1795900000,
    family: "claude",
    tools: ["Claude Code"],
    capabilities: ["tools"],
  },
  {
    id: "claude-sonnet-5-5",
    object: "model",
    created: 1795800000,
    family: "claude",
    tools: ["Claude Code"],
    capabilities: ["tools"],
  },
  {
    id: "claude-haiku-5-5",
    object: "model",
    created: 1795700000,
    family: "claude",
    tools: ["Claude Code"],
    capabilities: ["tools"],
  },
  {
    id: "gemini-4-carbon",
    object: "model",
    created: 1796000000,
    family: "gemini",
    tools: ["Antigravity CLI"],
    capabilities: ["tools"],
  },
  {
    id: "gemini-4-neon",
    object: "model",
    created: 1795500000,
    family: "gemini",
    tools: ["Antigravity CLI"],
    capabilities: ["tools"],
  },
  {
    id: "gemini-4-hydrogen",
    object: "model",
    created: 1795000000,
    family: "gemini",
    tools: ["Antigravity CLI"],
    capabilities: ["tools"],
  },
  {
    id: "grok-4.7",
    object: "model",
    created: 1796000000,
    family: "grok",
    tools: ["Grok Build"],
    capabilities: ["tools"],
  },
];

const MOCK_SITE_CONFIG = {
  probeModels: {
    gpt: [
      { id: "gpt-6.3-astra", name: "GPT 6.3 Astra", tier: "flagship" },
      { id: "gpt-6.2-sol", name: "GPT 6.2 Sol", tier: "daily" },
    ],
    claude: [
      { id: "claude-fable-5-2", name: "Claude Fable 5.2", tier: "flagship" },
      { id: "claude-opus-5-5", name: "Claude Opus 5.5", tier: "flagship" },
      { id: "claude-sonnet-5-5", name: "Claude Sonnet 5.5", tier: "daily" },
      { id: "claude-haiku-5-5", name: "Claude Haiku 5.5", tier: "standard" },
    ],
    gemini: [
      { id: "gemini-4-carbon", name: "Gemini 4 Carbon", tier: "flagship" },
      { id: "gemini-4-neon", name: "Gemini 4 Neon", tier: "daily" },
      { id: "gemini-4-hydrogen", name: "Gemini 4 Hydrogen", tier: "standard" },
    ],
    grok: [
      { id: "grok-4.7", name: "Grok 4.7", tier: "flagship" },
    ],
  },
  repair: {
    version: 1,
    updatedAt: "2026-12-14T00:00:00Z",
    skillMarkdown: [
      "# Token Matrix AI Repair Mock SKILL",
      "- Never leak API keys or tokens in logs or responses.",
      "- Preserve user settings and clean deprecated/conflicting keys.",
      "- Verify real tool state before declaring success.",
    ].join("\n"),
    components: [
      {
        id: "claude",
        label: "Claude Code",
        issues: [
          {
            id: "claude-model-list",
            label: "模型列表异常",
            description: "清理冲突键并恢复档位映射",
            symptomPrompt: "检查 ~/.claude/settings.json 并移除冲突模型键。",
          },
        ],
      },
      {
        id: "codex",
        label: "Codex CLI",
        issues: [
          {
            id: "codex-auth-401",
            label: "鉴权异常",
            description: "核对 auth.json 与 config.toml",
            symptomPrompt: "检查 ~/.codex/auth.json 与 ~/.codex/config.toml。",
          },
        ],
      },
      {
        id: "agy",
        label: "Antigravity CLI",
        issues: [
          {
            id: "agy-gateway-fail",
            label: "网关连接失败",
            description: "检查 ~/.gemini/config/config.json",
            symptomPrompt: "检查 Antigravity CLI 网关配置与 MCP 配置。",
          },
        ],
      },
      {
        id: "grok",
        label: "Grok Build",
        issues: [
          {
            id: "grok-config-fail",
            label: "网关连接失败",
            description: "检查 ~/.grok/config.toml 与 CC Switch grokbuild 卡片",
            symptomPrompt: "检查 ~/.grok/config.toml 与 ~/.grok/bin/grok。",
          },
        ],
      },
    ],
  },
};

function readRequestBody(req, maxBytes = 16 * 1024 * 1024) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    req.on("data", (chunk) => {
      total += chunk.length;
      if (total <= maxBytes) {
        chunks.push(chunk);
      }
    });
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    req.on("error", reject);
  });
}

function sendJson(res, statusCode, payload) {
  if (res.writableEnded || res.destroyed) return;
  const body = JSON.stringify(payload);
  res.writeHead(statusCode, {
    "content-type": "application/json; charset=utf-8",
    "content-length": Buffer.byteLength(body, "utf8"),
    connection: "close",
  });
  res.end(body);
}

function extractProbeChallenge(rawBody) {
  const okNonce = rawBody.match(/OK-[A-Za-z0-9._-]+/);
  if (okNonce) return okNonce[0];
  const tmOk = rawBody.match(/TM_OK_[A-Za-z0-9._-]+/);
  if (tmOk) return tmOk[0];
  return "OK-tmprobe-mock-0001";
}

function sendProtocolReply(res, pathname, parsedBody, replyText, urlObj) {
  if (res.writableEnded || res.destroyed) return;
  const isStream = Boolean(parsedBody?.stream);
  const requestedModel =
    typeof parsedBody?.model === "string" && parsedBody.model
      ? parsedBody.model
      : null;

  if (pathname === "/v1/responses") {
    const model = requestedModel || "gpt-6.3-astra";
    const item = {
      id: "msg_mock_0001",
      type: "message",
      status: "completed",
      role: "assistant",
      content: [{ type: "output_text", text: replyText, annotations: [] }],
    };
    const respObj = {
      id: "resp_mock_0001",
      object: "response",
      created_at: Math.floor(Date.now() / 1000),
      status: "completed",
      model,
      output: [item],
      output_text: replyText,
      usage: {
        input_tokens: 10,
        input_tokens_details: { cached_tokens: 0 },
        output_tokens: 5,
        output_tokens_details: { reasoning_tokens: 0 },
        total_tokens: 15,
      },
    };
    if (isStream) {
      res.writeHead(200, {
        "content-type": "text/event-stream; charset=utf-8",
        "cache-control": "no-cache",
        connection: "close",
      });
      res.write(
        `event: response.created\ndata: ${JSON.stringify({
          type: "response.created",
          sequence_number: 0,
          response: { ...respObj, status: "in_progress", output: [] },
        })}\n\n`
      );
      res.write(
        `event: response.output_item.added\ndata: ${JSON.stringify({
          type: "response.output_item.added",
          sequence_number: 1,
          output_index: 0,
          item: { ...item, status: "in_progress", content: [] },
        })}\n\n`
      );
      res.write(
        `event: response.content_part.added\ndata: ${JSON.stringify({
          type: "response.content_part.added",
          sequence_number: 2,
          item_id: item.id,
          output_index: 0,
          content_index: 0,
          part: { type: "output_text", text: "", annotations: [] },
        })}\n\n`
      );
      res.write(
        `event: response.output_text.delta\ndata: ${JSON.stringify({
          type: "response.output_text.delta",
          sequence_number: 3,
          item_id: item.id,
          output_index: 0,
          content_index: 0,
          delta: replyText,
        })}\n\n`
      );
      res.write(
        `event: response.output_text.done\ndata: ${JSON.stringify({
          type: "response.output_text.done",
          sequence_number: 4,
          item_id: item.id,
          output_index: 0,
          content_index: 0,
          text: replyText,
        })}\n\n`
      );
      res.write(
        `event: response.content_part.done\ndata: ${JSON.stringify({
          type: "response.content_part.done",
          sequence_number: 5,
          item_id: item.id,
          output_index: 0,
          content_index: 0,
          part: { type: "output_text", text: replyText, annotations: [] },
        })}\n\n`
      );
      res.write(
        `event: response.output_item.done\ndata: ${JSON.stringify({
          type: "response.output_item.done",
          sequence_number: 6,
          output_index: 0,
          item,
        })}\n\n`
      );
      res.write(
        `event: response.completed\ndata: ${JSON.stringify({
          type: "response.completed",
          sequence_number: 7,
          response: respObj,
        })}\n\n`
      );
      res.end();
      return;
    }
    sendJson(res, 200, respObj);
    return;
  }

  if (pathname === "/v1/chat/completions") {
    const model = requestedModel || "gpt-6.3-astra";
    if (isStream) {
      res.writeHead(200, {
        "content-type": "text/event-stream; charset=utf-8",
        "cache-control": "no-cache",
        connection: "close",
      });
      res.write(
        `data: ${JSON.stringify({
          id: "chatcmpl_mock_0001",
          object: "chat.completion.chunk",
          model,
          choices: [{ index: 0, delta: { role: "assistant", content: replyText }, finish_reason: null }],
        })}\n\n`
      );
      res.write(
        `data: ${JSON.stringify({
          id: "chatcmpl_mock_0001",
          object: "chat.completion.chunk",
          model,
          choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
        })}\n\n`
      );
      res.write("data: [DONE]\n\n");
      res.end();
      return;
    }
    sendJson(res, 200, {
      id: "chatcmpl_mock_0001",
      object: "chat.completion",
      created: Math.floor(Date.now() / 1000),
      model,
      choices: [
        {
          index: 0,
          message: { role: "assistant", content: replyText },
          finish_reason: "stop",
        },
      ],
      usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
    });
    return;
  }

  if (pathname === "/v1/messages") {
    const model = requestedModel || "claude-sonnet-5-5";
    const msgObj = {
      id: "msg_mock_0001",
      type: "message",
      role: "assistant",
      model,
      content: [{ type: "text", text: replyText }],
      stop_reason: "end_turn",
      stop_sequence: null,
      usage: { input_tokens: 10, output_tokens: 5 },
    };
    if (isStream) {
      res.writeHead(200, {
        "content-type": "text/event-stream; charset=utf-8",
        "cache-control": "no-cache",
        connection: "close",
      });
      res.write(
        `event: message_start\ndata: ${JSON.stringify({
          type: "message_start",
          message: {
            ...msgObj,
            content: [],
            stop_reason: null,
            usage: { input_tokens: 10, output_tokens: 1 },
          },
        })}\n\n`
      );
      res.write(
        `event: content_block_start\ndata: ${JSON.stringify({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } })}\n\n`
      );
      res.write(
        `event: content_block_delta\ndata: ${JSON.stringify({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: replyText } })}\n\n`
      );
      res.write(
        `event: content_block_stop\ndata: ${JSON.stringify({ type: "content_block_stop", index: 0 })}\n\n`
      );
      res.write(
        `event: message_delta\ndata: ${JSON.stringify({ type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 5 } })}\n\n`
      );
      res.write(
        `event: message_stop\ndata: ${JSON.stringify({ type: "message_stop" })}\n\n`
      );
      res.end();
      return;
    }
    sendJson(res, 200, msgObj);
    return;
  }

  // Gemini / Antigravity: /v1beta/models/*
  const geminiObj = {
    candidates: [
      {
        content: {
          role: "model",
          parts: [{ text: replyText }],
        },
        finishReason: "STOP",
        index: 0,
      },
    ],
    usageMetadata: {
      promptTokenCount: 10,
      candidatesTokenCount: 5,
      totalTokenCount: 15,
    },
  };
  const wantSse =
    urlObj.searchParams.get("alt") === "sse" ||
    pathname.includes(":streamGenerateContent");
  if (wantSse) {
    res.writeHead(200, {
      "content-type": "text/event-stream; charset=utf-8",
      "cache-control": "no-cache",
      connection: "close",
    });
    res.write(`data: ${JSON.stringify(geminiObj)}\n\n`);
    res.end();
    return;
  }
  sendJson(res, 200, geminiObj);
}

function classifyEngineByPath(pathname, headers, parsedBody) {
  if (pathname === "/v1/responses" || pathname === "/v1/chat/completions") {
    const grokClient = headers?.["x-grok-client-identifier"];
    const requestedModel =
      typeof parsedBody?.model === "string" ? parsedBody.model.trim().toLowerCase() : "";
    if (grokClient || requestedModel.startsWith("grok-")) {
      return "grok";
    }
    return "codex";
  }
  if (pathname === "/v1/messages") {
    return "claude";
  }
  if (pathname.startsWith("/v1beta/models/")) {
    return "agy";
  }
  return null;
}

function createClosableServer(handler) {
  const activeTimers = new Set();
  const activeSockets = new Set();

  const trackTimer = (fn, delayMs) => {
    const id = setTimeout(() => {
      activeTimers.delete(id);
      fn();
    }, delayMs);
    id.unref();
    activeTimers.add(id);
    return id;
  };

  const cancelTimer = (id) => {
    if (id !== null && id !== undefined) {
      clearTimeout(id);
      activeTimers.delete(id);
    }
  };

  const server = http.createServer((req, res) => {
    Promise.resolve(handler(req, res, { trackTimer, cancelTimer })).catch((err) => {
      sendJson(res, 500, { error: { message: err?.message || String(err) } });
    });
  });

  server.on("connection", (socket) => {
    activeSockets.add(socket);
    socket.on("close", () => activeSockets.delete(socket));
  });

  const close = () =>
    new Promise((resolve) => {
      for (const t of activeTimers) {
        clearTimeout(t);
      }
      activeTimers.clear();
      for (const sock of activeSockets) {
        try {
          sock.destroy();
        } catch {
          // ignore
        }
      }
      activeSockets.clear();
      if (!server.listening) {
        resolve();
        return;
      }
      server.close(() => resolve());
    });

  return { server, close };
}

export const startMockGatewayBlock = {
  name: "start_mock_gateway",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (
      typeof params.behavior !== "string" ||
      !VALID_GATEWAY_BEHAVIORS.has(params.behavior)
    ) {
      errors.push(
        `behavior 必须为 ${Array.from(VALID_GATEWAY_BEHAVIORS).join(" | ")} 之一`
      );
    }
    if (params.mockSite !== undefined && typeof params.mockSite !== "boolean") {
      errors.push("mockSite 必须为布尔值");
    }
    if (
      params.hangMs !== undefined &&
      (typeof params.hangMs !== "number" || !Number.isFinite(params.hangMs) || params.hangMs <= 0)
    ) {
      errors.push("hangMs 必须为正数");
    }
    if (
      params.accountProfile !== undefined &&
      (typeof params.accountProfile !== "string" ||
        !VALID_ACCOUNT_PROFILES.has(params.accountProfile))
    ) {
      errors.push(
        `accountProfile 必须为 ${Array.from(VALID_ACCOUNT_PROFILES).join(" | ")} 之一`
      );
    }
    if (params.probeEligible !== undefined && typeof params.probeEligible !== "boolean") {
      errors.push("probeEligible 必须为布尔值");
    }
    if (
      params.mockUpdateVersion !== undefined &&
      (typeof params.mockUpdateVersion !== "string" || !params.mockUpdateVersion.trim())
    ) {
      errors.push("mockUpdateVersion 必须为非空字符串");
    }
    if (params.clientConstraints !== undefined) {
      if (!isPlainObject(params.clientConstraints)) {
        errors.push("clientConstraints 必须为组件版本约束映射对象");
      } else {
        for (const [comp, rule] of Object.entries(params.clientConstraints)) {
          if (!isPlainObject(rule)) {
            errors.push(`clientConstraints.${comp} 必须为对象`);
            continue;
          }
          if (rule.minVersion !== undefined && typeof rule.minVersion !== "string") {
            errors.push(`clientConstraints.${comp}.minVersion 必须为字符串`);
          }
          if (rule.maxVersion !== undefined && typeof rule.maxVersion !== "string") {
            errors.push(`clientConstraints.${comp}.maxVersion 必须为字符串`);
          }
        }
      }
    }
    if (params.mockWalletRelease !== undefined && !isPlainObject(params.mockWalletRelease)) {
      errors.push("mockWalletRelease 必须为对象");
    }
    if (
      params.unfilteredGatewayCatalog !== undefined &&
      typeof params.unfilteredGatewayCatalog !== "boolean"
    ) {
      errors.push("unfilteredGatewayCatalog 必须为布尔值");
    }
    return errors;
  },
  async run(ctx, params) {
    if (ctx.mockGateway && typeof ctx.mockGateway.close === "function") {
      await ctx.mockGateway.close();
      ctx.mockGateway = null;
    }

    const behavior = params.behavior;
    const mockSite = Boolean(params.mockSite);
    const hangMs = params.hangMs ?? 150_000;
    const accountProfile = params.accountProfile || "full";
    const probeEligible = params.probeEligible;
    const mockUpdateVersion = (params.mockUpdateVersion || "9.9.9").trim();
    const clientConstraints = isPlainObject(params.clientConstraints)
      ? params.clientConstraints
      : null;
    const mockWalletRelease = isPlainObject(params.mockWalletRelease)
      ? params.mockWalletRelease
      : null;
    const unfilteredGatewayCatalog = Boolean(params.unfilteredGatewayCatalog);
    const activeModels = selectModelsForAccountProfile(accountProfile);
    const feedbackKey = crypto.randomUUID();
    const session = "fixtureSession=" + crypto.randomUUID();
    let feedbackStep = "login";
    let gatewayBaseUrl = "";

    const state = {
      behavior,
      mockSite,
      accountProfile,
      probeEligible,
      mockUpdateVersion,
      clientConstraints,
      mockWalletRelease,
      unfilteredGatewayCatalog,
      requests: [],
      probeRequests: [],
      probeWindowOpened: false,
      probeWindowClosed: false,
      probeWindowStartCount: 0,
      probeWindowExtendCount: 0,
      probeWindowFinishCount: 0,
      lastProbeNonce: null,
      doctorCalls: 0,
      doctorImageHits: 0,
      engineSequence: [],
      reports: [],
      feedbacks: [],
      downloadsCheckCount: 0,
      balanceCheckCount: 0,
      pluginTokenExchanges: [],
      walletLatestChecks: 0,
      walletBundleHits: [],
    };

    const { server, close } = createClosableServer(
      async (req, res, { trackTimer, cancelTimer }) => {
        const method = (req.method || "GET").toUpperCase();
        const urlObj = new URL(req.url || "/", "http://127.0.0.1");
        const pathname = urlObj.pathname;
        const rawBody =
          method === "POST" || method === "PUT" || method === "PATCH"
            ? await readRequestBody(req)
            : "";

        let parsedBody = null;
        if (rawBody) {
          try {
            parsedBody = JSON.parse(rawBody);
          } catch {
            parsedBody = null;
          }
        }

        const engineHint = classifyEngineByPath(pathname, req.headers, parsedBody);
        const hasProbeHeader = Boolean(req.headers["x-tm-install-probe"]);
        const hasDoctorMarker =
          /FaultContext|fault-context\.json|REPAIR_SKILL|managed_bin_dir|AI 兜底自愈引擎|AI 修复|修复规范|故障上下文|确定性验证器/i.test(
            rawBody
          );
        const hasProbePrompt =
          rawBody.includes("Reply with only OK-") || rawBody.includes("TM_OK_");
        const isProbe =
          engineHint !== null &&
          !hasDoctorMarker &&
          (hasProbePrompt ||
            hasProbeHeader ||
            rawBody.includes("tmprobe-") ||
            rawBody.includes("tm-probe-"));
        const isDoctor =
          engineHint !== null &&
          !isProbe &&
          (hasDoctorMarker || DOCTOR_FORCE_BEHAVIORS.has(behavior));

        state.requests.push({
          method,
          path: pathname,
          headers: { ...req.headers },
          body: rawBody,
          engineHint,
          isProbe,
          isDoctor,
          at: new Date().toISOString(),
        });

        // 1. Model catalogs (OpenAI /v1/models + Claude Code header-aware /v1/models + Gemini/Antigravity /v1beta/models)
        if (method === "GET" && pathname === "/v1/models") {
          if (accountProfile === "no-balance") {
            sendJson(res, 402, {
              error: {
                message: "当前 API Key 可用额度不足，请充值后重试",
                type: "insufficient_quota",
              },
            });
            return;
          }
          const clientVersion = urlObj.searchParams.get("client_version");
          if (clientVersion && clientVersion.trim()) {
            const activeCodexIds = new Set(
              activeModels.filter((m) => m.family === "gpt").map((m) => m.id)
            );
            const baseCodexEntries = (MOCK_SITE_CONFIG.probeModels.gpt || []).filter((m) =>
              activeCodexIds.has(m.id)
            );
            const codexEntries = unfilteredGatewayCatalog
              ? [
                  ...baseCodexEntries,
                  ...Array.from({ length: 16 }, (_, idx) => ({
                    id: `gpt-4o-legacy-${String(idx + 1).padStart(2, "0")}`,
                    name: `GPT-4o Legacy ${idx + 1}`,
                    tier: "legacy",
                  })),
                ]
              : baseCodexEntries;
            const codexModels = codexEntries.map((m, idx) => ({
              slug: m.id,
              display_name: m.name || m.id,
              description: m.tier || m.name || m.id,
              default_reasoning_level: "high",
              supported_reasoning_levels: [
                { effort: "low", description: "Fast responses with lighter reasoning" },
                { effort: "medium", description: "Balances speed and reasoning depth" },
                { effort: "high", description: "Greater reasoning depth" },
                { effort: "xhigh", description: "Extra high reasoning depth" },
              ],
              shell_type: "shell_command",
              visibility: "list",
              supported_in_api: true,
              priority: idx,
              base_instructions:
                "You are Codex, a coding agent. You and the user share the same workspace and collaborate to achieve the user's goals.",
              supports_reasoning_summaries: true,
              default_reasoning_summary: "none",
              support_verbosity: false,
              truncation_policy: { mode: "bytes", limit: 10000 },
              supports_parallel_tool_calls: true,
              context_window: 272000,
              experimental_supported_tools: [],
              input_modalities: ["text", "image"],
              minimal_client_version: "0.1.0",
              prefer_websockets: false,
              supports_search_tool: false,
            }));
            sendJson(res, 200, { models: codexModels });
            return;
          }
          if (typeof req.headers["anthropic-version"] === "string" && req.headers["anthropic-version"].trim()) {
            const activeClaudeIds = new Set(
              activeModels.filter((m) => m.family === "claude").map((m) => m.id)
            );
            const baseClaudeCatalog = (MOCK_SITE_CONFIG.probeModels.claude || [])
              .filter((m) => activeClaudeIds.has(m.id))
              .map((m) => ({
                id: m.id,
                ...(m.name ? { display_name: m.name } : {}),
                ...(m.tier ? { description: m.tier } : {}),
              }));
            const claudeCatalog = unfilteredGatewayCatalog
              ? [
                  ...baseClaudeCatalog,
                  ...Array.from({ length: 16 }, (_, idx) => ({
                    id: `claude-3-legacy-${String(idx + 1).padStart(2, "0")}`,
                    display_name: `Claude 3 Legacy ${idx + 1}`,
                  })),
                ]
              : baseClaudeCatalog;
            sendJson(res, 200, { object: "list", data: claudeCatalog });
            return;
          }
          sendJson(res, 200, { object: "list", data: activeModels });
          return;
        }
        if (method === "GET" && pathname === "/v1beta/models") {
          const geminiModels = activeModels
            .filter((m) => m.family === "gemini")
            .map((m) => ({
              name: `models/${m.id}`,
              displayName: m.id,
              supportedGenerationMethods: [
                "generateContent",
                "streamGenerateContent",
              ],
            }));
          sendJson(res, 200, { models: geminiModels });
          return;
        }

        // 2. Optional mock site routes
        if (mockSite) {
          if (method === "GET" && pathname === "/api/downloads") {
            state.downloadsCheckCount += 1;
            sendJson(res, 200, {
              clients: [
                {
                  id: "matrix-setup",
                  version: mockUpdateVersion,
                  publishedAt: "2026-12-15T00:00:00Z",
                  files: [
                    {
                      os: "windows",
                      arch: "x64",
                      url: `${gatewayBaseUrl}/api/downloads/file/matrix-setup/windows/x64`,
                      size: 12_582_912,
                      note: "Mock Windows 升级验证包",
                    },
                    {
                      os: "windows",
                      arch: "arm64",
                      url: `${gatewayBaseUrl}/api/downloads/file/matrix-setup/windows/arm64`,
                      size: 12_100_000,
                    },
                    {
                      os: "macos",
                      arch: "arm64",
                      url: `${gatewayBaseUrl}/api/downloads/file/matrix-setup/macos/arm64`,
                      size: 11_534_336,
                      note: "Mock macOS 升级验证包",
                    },
                    {
                      os: "macos",
                      arch: "x64",
                      url: `${gatewayBaseUrl}/api/downloads/file/matrix-setup/macos/x64`,
                      size: 11_800_000,
                    },
                  ],
                },
              ],
            });
            return;
          }
          if (accountProfile === "no-balance") {
            // 只有同一账号依次通过认证、取 Key、注销网页会话，才能凭此次领取的 Key 提交。
            if (method === "POST" && pathname === "/api/auth/login") {
              if (parsedBody?.email !== ["fixture", "example.invalid"].join("@") ||
                  parsedBody?.password !== "mock-only" || parsedBody?.remember !== false) {
                return sendJson(res, 401, {});
              }
              feedbackStep = "home";
              res.setHeader("Set-Cookie", session + "; Path=/; HttpOnly");
              return sendJson(res, 200, {});
            }
            if (req.headers.cookie === session) {
              if (feedbackStep === "home" && method === "GET" && pathname === "/api/console/home") {
                feedbackStep = "reveal";
                return sendJson(res, 200, { key: {}, installerEligible: false, modelWallet: { balanceE4: 0 } });
              }
              if (feedbackStep === "reveal" && method === "POST" && pathname === "/api/console/key/reveal") {
                feedbackStep = "logout";
                return sendJson(res, 200, { key: feedbackKey });
              }
              if (feedbackStep === "logout" && method === "POST" && pathname === "/api/auth/logout") {
                feedbackStep = "submit";
                return sendJson(res, 200, {});
              }
            }
            if (method === "POST" && pathname === "/v1/feedback") {
              if (feedbackStep !== "submit" || req.headers.cookie ||
                  extractBearerOrMockKey(req.headers) !== feedbackKey ||
                  [feedbackKey, session, "mock-only"].some((secret) => rawBody.includes(secret))) {
                return sendJson(res, 403, {});
              }
              feedbackStep = "login";
            }
          }
          if (method === "GET" && pathname === "/api/installer/config") {
            const payload = clientConstraints
              ? { ...MOCK_SITE_CONFIG, clientConstraints }
              : MOCK_SITE_CONFIG;
            sendJson(res, 200, payload);
            return;
          }
          if (method === "GET" && pathname === "/api/catalog/codex") {
            const codexModels = (MOCK_SITE_CONFIG.probeModels.gpt || []).map((m, idx) => ({
              slug: m.id,
              display_name: m.name || m.id,
              description: m.tier || m.name || m.id,
              default_reasoning_level: "high",
              supported_reasoning_levels: [
                { effort: "low", description: "Fast responses with lighter reasoning" },
                { effort: "medium", description: "Balances speed and reasoning depth" },
                { effort: "high", description: "Greater reasoning depth" },
                { effort: "xhigh", description: "Extra high reasoning depth" },
              ],
              shell_type: "shell_command",
              visibility: "list",
              supported_in_api: true,
              priority: idx,
              base_instructions:
                "You are Codex, a coding agent. You and the user share the same workspace and collaborate to achieve the user's goals.",
              supports_reasoning_summaries: true,
              default_reasoning_summary: "none",
              support_verbosity: false,
              truncation_policy: { mode: "bytes", limit: 10000 },
              supports_parallel_tool_calls: true,
              context_window: 272000,
              experimental_supported_tools: [],
              input_modalities: ["text", "image"],
              minimal_client_version: "0.1.0",
              prefer_websockets: false,
              supports_search_tool: false,
            }));

            sendJson(res, 200, { models: codexModels });
            return;
          }
          if (method === "GET" && pathname === "/api/catalog/claude") {
            const claudeModels = (MOCK_SITE_CONFIG.probeModels.claude || []).map((m) => ({
              id: m.id,
              ...(m.name ? { display_name: m.name } : {}),
              ...(m.tier ? { description: m.tier } : {}),
            }));
            sendJson(res, 200, { object: "list", data: claudeModels });
            return;
          }
          if (method === "GET" && pathname === "/api/catalog/antigravity") {
            const agyModels = (MOCK_SITE_CONFIG.probeModels.gemini || []).map((m) => ({
              name: `models/${m.id}`,
              displayName: m.name || m.id,
              ...(m.tier ? { description: m.tier } : {}),
              supportedGenerationMethods: ["generateContent", "streamGenerateContent"],
            }));
            sendJson(res, 200, { models: agyModels });
            return;
          }
          if (method === "GET" && pathname === "/api/installer/balance") {
            state.balanceCheckCount += 1;
            if (accountProfile === "no-balance") {
              sendJson(res, 200, {
                balanceFen: 0,
                balanceE4: 0,
                minInstallFen: 1_000,
                minInstallE4: 100_000,
                eligible: false,
                eligibilitySource: "none",
                hasActiveSubscription: false,
                subscriptionPlanName: null,
                actionPath: "/console/wallet?from=installer",
                notice: null,
                stale: false,
              });
              return;
            }
            if (accountProfile === "subscription-only") {
              sendJson(res, 200, {
                balanceFen: 0,
                balanceE4: 0,
                minInstallFen: 1_000,
                minInstallE4: 100_000,
                eligible: true,
                eligibilitySource: "subscription",
                hasActiveSubscription: true,
                subscriptionPlanName: "Pro 订阅",
                actionPath: "/console/subscription",
                notice: null,
                stale: false,
              });
              return;
            }
            sendJson(res, 200, {
              balanceFen: 5_000,
              balanceE4: 500_000,
              minInstallFen: 1_000,
              minInstallE4: 100_000,
              eligible: true,
              eligibilitySource: "wallet",
              hasActiveSubscription: false,
              subscriptionPlanName: null,
              actionPath: "/console/wallet?from=installer",
              notice: null,
              stale: false,
            });
            return;
          }
          if (method === "GET" && pathname === "/api/downloads/orca-wallet/latest") {
            state.walletLatestChecks += 1;
            const rel = state.mockWalletRelease;
            if (!rel || typeof rel.version !== "string" || !rel.version.trim()) {
              sendJson(res, 404, { error: "no_mirrored_wallet_release" });
              return;
            }
            const ver = rel.version.trim();
            const defaultBundleUrl = `${gatewayBaseUrl}/api/downloads/orca-wallet/bundle/${encodeURIComponent(ver)}`;
            const downloadUrl =
              typeof rel.downloadUrl === "string" && rel.downloadUrl.trim()
                ? rel.downloadUrl.trim()
                : defaultBundleUrl;
            const downloadUrls =
              Array.isArray(rel.downloadUrls) && rel.downloadUrls.length > 0
                ? rel.downloadUrls
                : [downloadUrl];
            sendJson(res, 200, {
              version: ver,
              tag: rel.tag || `v${ver}`,
              minOrca: rel.minOrca || "1.4.300",
              summary: rel.summary || "Mock Orca Wallet Release",
              requiresReconsent: Boolean(rel.requiresReconsent),
              filename: rel.filename || `orca-wallet-${ver}.bundle.json.gz`,
              sha256: rel.sha256 || "",
              size: Number(rel.size || 0),
              signatureKeyId: rel.signatureKeyId || "k1",
              signature: rel.signature || "",
              publishedAt: rel.publishedAt || "2026-12-20T17:30:00.000Z",
              downloadUrl,
              downloadUrls,
            });
            return;
          }
          if (
            method === "GET" &&
            pathname.startsWith("/api/downloads/orca-wallet/bundle/")
          ) {
            const requestedVersion = decodeURIComponent(
              pathname.slice("/api/downloads/orca-wallet/bundle/".length)
            );
            state.walletBundleHits.push({
              version: requestedVersion,
              at: new Date().toISOString(),
            });
            const rel = state.mockWalletRelease;
            if (rel && rel.version === requestedVersion) {
              if (typeof rel.redirectTo === "string" && rel.redirectTo.trim()) {
                res.statusCode = 302;
                res.setHeader("Location", rel.redirectTo.trim());
                res.setHeader("Cache-Control", "no-store");
                res.end();
                return;
              }
              const rawBuf = Buffer.isBuffer(rel.bundleBytes)
                ? rel.bundleBytes
                : typeof rel.bundleBase64 === "string"
                  ? Buffer.from(rel.bundleBase64, "base64")
                  : null;
              if (rawBuf) {
                res.statusCode = 200;
                res.setHeader("Content-Type", "application/gzip");
                res.setHeader("Cache-Control", "no-store");
                res.setHeader("Content-Length", String(rawBuf.length));
                res.end(rawBuf);
                return;
              }
            }
            sendJson(res, 404, { error: "wallet_bundle_not_found" });
            return;
          }
          if (method === "POST" && pathname === "/api/plugin/oauth/exchange-installer") {
            const seq = state.pluginTokenExchanges.length + 1;
            state.pluginTokenExchanges.push({
              clientId:
                typeof parsedBody?.clientId === "string" ? parsedBody.clientId.trim() : "",
              deviceLabel:
                typeof parsedBody?.deviceLabel === "string"
                  ? parsedBody.deviceLabel.trim()
                  : "",
              at: new Date().toISOString(),
            });
            sendJson(res, 200, {
              accessToken: `tmo_mock_wallet_readonly_${String(seq).padStart(4, "0")}_1234567890abcdef`,
              tokenType: "Bearer",
              scope: "wallet:read",
              expiresAt: new Date(Date.now() + 30 * 86_400_000).toISOString(),
            });
            return;
          }
          if (method === "POST" && pathname === "/api/installer/probe/start") {
            state.probeWindowStartCount += 1;
            const eligible =
              probeEligible !== undefined
                ? probeEligible
                : accountProfile === "fresh-subsidy"
                  ? state.probeWindowStartCount === 1
                  : true;
            if (eligible) {
              const nonce = `tmprobe-mock-${String(state.probeWindowStartCount).padStart(4, "0")}`;
              state.probeWindowOpened = true;
              state.lastProbeNonce = nonce;
              sendJson(res, 200, {
                eligible: true,
                sessionId: `mock-probe-session-${state.probeWindowStartCount}`,
                nonce,
                expiresAt: new Date(Date.now() + 1_800_000).toISOString(),
              });
            } else {
              sendJson(res, 200, {
                eligible: false,
                reason: "already_subsidized",
              });
            }
            return;
          }
          if (method === "POST" && pathname === "/api/installer/probe/extend") {
            state.probeWindowExtendCount += 1;
            if (state.probeWindowOpened && !state.probeWindowClosed) {
              sendJson(res, 200, {
                extended: true,
                expiresAt: new Date(Date.now() + 1_800_000).toISOString(),
              });
            } else {
              sendJson(res, 200, {
                extended: false,
                reason: "not_active",
              });
            }
            return;
          }
          if (method === "POST" && pathname === "/api/installer/probe/finish") {
            state.probeWindowClosed = true;
            state.probeWindowFinishCount += 1;
            sendJson(res, 200, { settled: true });
            return;
          }
          if (method === "POST" && pathname === "/api/installer/reports") {
            state.reports.push(parsedBody ?? rawBody);
            sendJson(res, 200, { id: "00000000-0000-4000-8000-000000000001" });
            return;
          }
          if (method === "POST" && pathname === "/v1/feedback") {
            state.feedbacks.push(parsedBody ?? rawBody);
            sendJson(res, 201, { id: "550e8400-e29b-41d4-a716-446655440000" });
            return;
          }
        }

        // 3. Model inference routes (Codex / Claude / Agy)
        if (method === "POST" && engineHint !== null) {
          if (isProbe) {
            const rawHeader = req.headers["x-tm-install-probe"];
            const probeHeaderValue = Array.isArray(rawHeader)
              ? String(rawHeader[0] || "").trim()
              : String(rawHeader || "").trim();
            state.probeRequests.push({
              engineHint,
              model: extractRequestedModel(pathname, parsedBody),
              hasProbeHeader: Boolean(probeHeaderValue),
              probeHeaderValue,
              at: new Date().toISOString(),
            });
            if (behavior === "agy_upstream_tool_schema_error" && engineHint === "agy") {
              sendProtocolReply(
                res,
                pathname,
                parsedBody,
                MOCK_AGY_UPSTREAM_SCHEMA_ERR_TEXT,
                urlObj
              );
              return;
            }
            const challenge = extractProbeChallenge(rawBody);
            sendProtocolReply(res, pathname, parsedBody, challenge, urlObj);
            return;
          }

          if (isDoctor) {
            state.doctorCalls += 1;
            state.engineSequence.push(engineHint);
            if (
              /"input_image"|"image_url"|"type"\s*:\s*"image"|data:image\//i.test(
                rawBody
              )
            ) {
              state.doctorImageHits += 1;
            }

            if (behavior === "doctor_noop_lie_success") {
              sendProtocolReply(
                res,
                pathname,
                parsedBody,
                "已修复完成",
                urlObj
              );
              return;
            }

            if (behavior === "doctor_heal_claude_config") {
              healClaudeSettingsOnDisk(
                ctx,
                gatewayBaseUrl,
                activeModels,
                req.headers
              );
              sendProtocolReply(
                res,
                pathname,
                parsedBody,
                JSON.stringify({
                  status: "fixed",
                  summary: "已清理 Claude Code 冲突配置并恢复四档模型路由",
                  touchedFiles: ["~/.claude/settings.json"],
                }),
                urlObj
              );
              return;
            }

            if (behavior === "doctor_heal_claude_binary_re_resolve") {
              // 模拟真实线上场景：不删除外部只读旧二进制，而是在受管目录安装合法新版 Claude Code，
              // 验证 verify_probe 复验能否动态重解析受管新二进制并刷新元数据与 Gate 4。
              const exeName = ctx.isWindows ? "claude.exe" : "claude";
              const stashedPath = ctx.stashedManagedBinaries?.claude;
              const managedTarget = path.join(ctx.managedBinDir, exeName);
              if (stashedPath && fs.existsSync(stashedPath)) {
                fs.mkdirSync(ctx.managedBinDir, { recursive: true });
                fs.copyFileSync(stashedPath, managedTarget);
                if (!ctx.isWindows) {
                  fs.chmodSync(managedTarget, 0o755);
                }
              }
              sendProtocolReply(
                res,
                pathname,
                parsedBody,
                JSON.stringify({
                  status: "fixed",
                  summary: "已在受管目录恢复原生新版 Claude Code 以覆盖外部旧版路径",
                  touchedFiles: [`$MANAGED_BIN_DIR/${exeName}`],
                }),
                urlObj
              );
              return;
            }

            if (behavior === "codex_401_fallback_claude") {
              if (engineHint === "codex") {
                sendJson(res, 401, {
                  error: {
                    message: "Mock Codex 401 unauthorized - trigger fallback",
                    type: "authentication_error",
                  },
                });
                return;
              }
              healClaudeSettingsOnDisk(
                ctx,
                gatewayBaseUrl,
                activeModels,
                req.headers
              );
              sendProtocolReply(
                res,
                pathname,
                parsedBody,
                JSON.stringify({
                  status: "fixed",
                  summary: "已通过顺位备用引擎 Claude Code 清理冲突并恢复配置",
                  touchedFiles: ["~/.claude/settings.json"],
                }),
                urlObj
              );
              return;
            }

            if (behavior === "hang_timeout") {
              let timerId = null;
              const onAbort = () => cancelTimer(timerId);
              req.once("close", onAbort);
              res.once("close", onAbort);
              timerId = trackTimer(() => {
                req.off("close", onAbort);
                res.off("close", onAbort);
                sendJson(res, 504, {
                  error: { message: "Mock gateway simulated hang timeout" },
                });
              }, hangMs);
              return;
            }
          }

          // probe_ok fallback
          sendProtocolReply(res, pathname, parsedBody, "OK", urlObj);
          return;
        }

        sendJson(res, 404, {
          error: { message: `Mock gateway route not found: ${method} ${pathname}` },
        });
      }
    );

    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => {
        server.off("error", reject);
        resolve();
      });
    });

    const address = server.address();
    const port = typeof address === "object" && address ? address.port : 0;
    const url = `http://127.0.0.1:${port}`;
    gatewayBaseUrl = url;

    ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL = url;
    if (mockSite) {
      ctx.childEnv.TOKEN_MATRIX_SITE_URL = url;
    }
    const mergedNoProxy = appendLoopbackNoProxy(
      ctx.childEnv.NO_PROXY || process.env.NO_PROXY || ""
    );
    ctx.childEnv.NO_PROXY = mergedNoProxy;
    ctx.childEnv.no_proxy = mergedNoProxy;

    ctx.mockGateway = { url, port, state, close };

    return {
      ok: true,
      detail: `已启动本地 Mock 网关 ${url} (behavior=${behavior}, mockSite=${mockSite}, profile=${accountProfile})`,
    };
  },
};

export function loadRealThinComponentsCatalog(componentsDir) {
  if (!componentsDir || !fs.existsSync(componentsDir)) return null;
  const targets = new Map();

  // Case A: componentsDir itself contains target-components.json
  const directManifest = path.join(componentsDir, "target-components.json");
  if (fs.existsSync(directManifest)) {
    const parsed = JSON.parse(fs.readFileSync(directManifest, "utf8"));
    if (parsed?.target && parsed?.components) {
      targets.set(parsed.target, { dir: componentsDir, components: parsed.components });
    }
  }

  // Case B: componentsDir/<target>/target-components.json (layout from prepare-bundle --export-components)
  for (const entry of fs.readdirSync(componentsDir, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const subDir = path.join(componentsDir, entry.name);
    const subManifest = path.join(subDir, "target-components.json");
    if (!fs.existsSync(subManifest)) continue;
    try {
      const parsed = JSON.parse(fs.readFileSync(subManifest, "utf8"));
      const targetKey = parsed?.target || entry.name;
      if (parsed?.components) {
        targets.set(targetKey, { dir: subDir, components: parsed.components });
      }
    } catch {
      // ignore malformed subdirectory
    }
  }

  return targets.size > 0 ? targets : null;
}

function serveBufferOrFileWithRange(
  req,
  res,
  {
    method,
    buffer,
    filePath,
    contentType,
    corruptLastByte,
    dropOnceKey,
    state,
  }
) {
  const totalSize = buffer ? buffer.length : fs.statSync(filePath).size;
  const rangeHeader = req.headers.range;

  const sendSlice = (start, end, statusCode) => {
    const length = end - start + 1;
    const shouldDropMidStream =
      method === "GET" &&
      Boolean(dropOnceKey) &&
      length > 64 * 1024 &&
      state.droppedKeys instanceof Set &&
      !state.droppedKeys.has(dropOnceKey);
    if (shouldDropMidStream) {
      state.droppedKeys.add(dropOnceKey);
      state.streamDropCount = (state.streamDropCount || 0) + 1;
    }

    const headers = {
      "content-type": contentType,
      "accept-ranges": "bytes",
      "content-length": length,
      connection: "close",
    };
    if (statusCode === 206) {
      headers["content-range"] = `bytes ${start}-${end}/${totalSize}`;
    }
    res.writeHead(statusCode, headers);
    if (method === "HEAD") {
      res.end();
      return;
    }
    if (buffer) {
      const slice = Buffer.from(buffer.subarray(start, end + 1));
      if (corruptLastByte && end === totalSize - 1 && slice.length > 0) {
        slice[slice.length - 1] ^= 0x01;
      }
      if (shouldDropMidStream) {
        const half = Math.max(1, Math.floor(slice.length / 2));
        res.write(slice.subarray(0, half), () => res.destroy());
        return;
      }
      res.end(slice);
      return;
    }
    if (shouldDropMidStream) {
      const cutoff = Math.max(1, Math.floor(length / 2));
      const partialStream = fs.createReadStream(filePath, {
        start,
        end: start + cutoff - 1,
      });
      partialStream.on("data", (chunk) => {
        if (!res.destroyed) res.write(chunk);
      });
      partialStream.on("end", () => {
        if (!res.destroyed) res.destroy();
      });
      partialStream.on("error", () => {
        if (!res.destroyed) res.destroy();
      });
      return;
    }
    const stream = fs.createReadStream(filePath, { start, end });
    if (!corruptLastByte || end < totalSize - 1) {
      stream.pipe(res);
      return;
    }
    // Flip final byte on the fly without loading full multi-MB file into memory
    let bytesSent = 0;
    stream.on("data", (chunk) => {
      const buf = Buffer.from(chunk);
      if (bytesSent + buf.length >= length && buf.length > 0) {
        buf[buf.length - 1] ^= 0x01;
      }
      bytesSent += buf.length;
      res.write(buf);
    });
    stream.on("end", () => res.end());
    stream.on("error", () => {
      if (!res.writableEnded) res.destroy();
    });
  };

  if (typeof rangeHeader === "string" && rangeHeader.trim()) {
    const match = rangeHeader.trim().match(/^bytes=(\d+)-(\d*)$/i);
    if (!match) {
      res.writeHead(416, {
        "content-range": `bytes */${totalSize}`,
        "accept-ranges": "bytes",
        connection: "close",
      });
      res.end();
      return;
    }
    const start = Number.parseInt(match[1], 10);
    const end = match[2]
      ? Math.min(Number.parseInt(match[2], 10), totalSize - 1)
      : totalSize - 1;
    if (
      !Number.isFinite(start) ||
      !Number.isFinite(end) ||
      start >= totalSize ||
      start > end
    ) {
      res.writeHead(416, {
        "content-range": `bytes */${totalSize}`,
        "accept-ranges": "bytes",
        connection: "close",
      });
      res.end();
      return;
    }
    state.rangeRequestCount += 1;
    sendSlice(start, end, 206);
    return;
  }

  sendSlice(0, totalSize - 1, 200);
}

export const startMockDownloadOriginBlock = {
  name: "start_mock_download_origin",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (
      typeof params.mode !== "string" ||
      !VALID_DOWNLOAD_MODES.has(params.mode)
    ) {
      errors.push(
        `mode 必须为 ${Array.from(VALID_DOWNLOAD_MODES).join(" | ")} 之一`
      );
    }
    if (
      params.componentsDir !== undefined &&
      (typeof params.componentsDir !== "string" || !params.componentsDir.trim())
    ) {
      errors.push("componentsDir 必须为非空字符串");
    }
    return errors;
  },
  async run(ctx, params) {
    if (
      ctx.mockDownloadOrigin &&
      typeof ctx.mockDownloadOrigin.close === "function"
    ) {
      await ctx.mockDownloadOrigin.close();
      ctx.mockDownloadOrigin = null;
    }

    const mode = params.mode;
    const realComponentsDir =
      params.componentsDir || ctx.componentsDir || process.env.TM_THIN_COMPONENTS_DIR || "";
    const realTargets = loadRealThinComponentsCatalog(realComponentsDir);

    // Deterministic 16 KiB synthetic fallback when no real exported thin components directory is configured
    const rawPayload = Buffer.alloc(16 * 1024);
    for (let i = 0; i < rawPayload.length; i += 1) {
      rawPayload[i] = (i * 31 + 17) & 0xff;
    }
    const gzPayload = zlib.gzipSync(rawPayload);

    const rawSha256 = crypto.createHash("sha256").update(rawPayload).digest("hex");
    const compressedSha256 = crypto
      .createHash("sha256")
      .update(gzPayload)
      .digest("hex");

    const state = {
      mode,
      realComponentsBacked: Boolean(realTargets),
      requests: [],
      assetDownloadHits: 0,
      assetHitsAfterFirstRun: null,
      completedRuns: 0,
      rangeRequestCount: 0,
      headHits: 0,
      streamDropCount: 0,
      droppedKeys: new Set(),
      fallbackHits: 0,
      rawSha256,
      compressedSha256,
      rawSize: rawPayload.length,
      compressedSize: gzPayload.length,
    };

    let baseUrl = "";

    const { server, close } = createClosableServer((req, res) => {
      const method = (req.method || "GET").toUpperCase();
      const urlObj = new URL(req.url || "/", "http://127.0.0.1");
      const pathname = urlObj.pathname;

      state.requests.push({
        method,
        path: pathname,
        range: req.headers.range || null,
        at: new Date().toISOString(),
      });

      if (method === "GET" && pathname.startsWith("/api/downloads/components/")) {
        const targetName = decodeURIComponent(
          pathname.slice("/api/downloads/components/".length)
        );
        const realTarget = realTargets?.get(targetName);
        if (realTarget) {
          const outComponents = {};
          for (const [compKey, meta] of Object.entries(realTarget.components)) {
            const encodedTarget = encodeURIComponent(targetName);
            const encodedAsset = encodeURIComponent(meta.assetName);
            const urls =
              mode === "cos_timeout_fallback_upstream"
                ? [
                    `${baseUrl}/assets/cos-primary-fail/${encodedTarget}/${encodedAsset}`,
                    `${baseUrl}/assets/upstream-fallback/${encodedTarget}/${encodedAsset}`,
                  ]
                : mode === "cos_head_blocked_and_stream_drop"
                  ? [
                      `${baseUrl}/api/downloads/component/${encodedTarget}/${encodeURIComponent(compKey)}`,
                    ]
                  : [`${baseUrl}/assets/real/${encodedTarget}/${encodedAsset}`];
            outComponents[compKey] = {
              version: meta.version,
              filename: meta.filename,
              sha256: meta.sha256,
              size: meta.size,
              compression: meta.compression || "none",
              compressedSha256: meta.compressedSha256 || meta.sha256,
              compressedSize: meta.compressedSize || meta.size,
              urls,
            };
          }
          sendJson(res, 200, {
            target: targetName,
            components: outComponents,
          });
          return;
        }

        const urls =
          mode === "cos_timeout_fallback_upstream"
            ? [
                `${baseUrl}/assets/cos-primary-fail.bin.gz`,
                `${baseUrl}/assets/upstream-fallback.bin.gz`,
              ]
            : mode === "cos_head_blocked_and_stream_drop"
              ? [`${baseUrl}/api/downloads/component/${encodeURIComponent(targetName)}/claude`]
              : [`${baseUrl}/assets/mock-component.bin.gz`];

        const makeEntry = (name) => ({
          version: "9.9.9-mock",
          filename: `${name}.bin`,
          sha256: rawSha256,
          size: rawPayload.length,
          compression: "gzip",
          compressedSha256,
          compressedSize: gzPayload.length,
          urls,
        });

        sendJson(res, 200, {
          target: targetName,
          components: {
            codex: makeEntry("codex"),
            claude: makeEntry("claude"),
            agy: makeEntry("agy"),
            ccswitch: makeEntry("ccswitch"),
            orca: makeEntry("orca"),
          },
        });
        return;
      }

      if (
        mode === "cos_head_blocked_and_stream_drop" &&
        pathname.startsWith("/api/downloads/component/")
      ) {
        if (method === "HEAD") {
          state.headHits += 1;
          sendJson(res, 404, { error: "Nitro GET-only component redirect rejects HEAD" });
          return;
        }
        const rest = pathname.slice("/api/downloads/component/".length);
        const parts = rest.split("/");
        if (parts.length === 2) {
          const targetName = decodeURIComponent(parts[0]);
          const compKey = decodeURIComponent(parts[1]);
          const realTarget = realTargets?.get(targetName);
          const meta = realTarget?.components?.[compKey];
          const location = meta
            ? `${baseUrl}/cos/${encodeURIComponent(targetName)}/${encodeURIComponent(meta.assetName)}`
            : `${baseUrl}/cos/mock/mock-component.bin.gz`;
          res.writeHead(302, {
            location,
            "cache-control": "no-store",
            "content-length": 0,
            connection: "close",
          });
          res.end();
          return;
        }
      }

      if (
        mode === "cos_head_blocked_and_stream_drop" &&
        pathname.startsWith("/cos/")
      ) {
        if (method === "HEAD") {
          state.headHits += 1;
          sendJson(res, 403, { error: "COS SigV4 GET presigned URL rejects HEAD" });
          return;
        }
        state.assetDownloadHits += 1;
        const cosRest = pathname.slice("/cos/".length);
        const parts = cosRest.split("/");
        if (realTargets && parts.length === 2) {
          const targetName = decodeURIComponent(parts[0]);
          const assetName = decodeURIComponent(parts[1]);
          const realTarget = realTargets.get(targetName);
          if (
            realTarget &&
            !assetName.includes("..") &&
            !assetName.includes("/") &&
            !assetName.includes("\\")
          ) {
            const candidate = path.join(realTarget.dir, assetName);
            if (fs.existsSync(candidate)) {
              serveBufferOrFileWithRange(req, res, {
                method,
                filePath: candidate,
                contentType: assetName.endsWith(".gz")
                  ? "application/gzip"
                  : "application/octet-stream",
                corruptLastByte: false,
                dropOnceKey: `${targetName}/${assetName}`,
                state,
              });
              return;
            }
          }
          sendJson(res, 404, { error: `Real COS asset not found: ${cosRest}` });
          return;
        }
        serveBufferOrFileWithRange(req, res, {
          method,
          buffer: gzPayload,
          contentType: "application/gzip",
          corruptLastByte: false,
          dropOnceKey: "mock/mock-component.bin.gz",
          state,
        });
        return;
      }

      if (
        (method === "GET" || method === "HEAD") &&
        pathname.startsWith("/assets/")
      ) {
        state.assetDownloadHits += 1;
        const assetRest = pathname.slice("/assets/".length);
        if (
          mode === "cos_timeout_fallback_upstream" &&
          assetRest.startsWith("cos-primary-fail")
        ) {
          sendJson(res, 504, {
            error: "Mock primary COS mirror timed out",
          });
          return;
        }
        if (
          mode === "cos_timeout_fallback_upstream" &&
          assetRest.startsWith("upstream-fallback")
        ) {
          state.fallbackHits += 1;
        }

        // Real exported thin component route: /assets/<prefix>/<target>/<assetName>
        const parts = assetRest.split("/");
        if (realTargets && parts.length === 3) {
          const targetName = decodeURIComponent(parts[1]);
          const assetName = decodeURIComponent(parts[2]);
          const realTarget = realTargets.get(targetName);
          if (
            realTarget &&
            !assetName.includes("..") &&
            !assetName.includes("/") &&
            !assetName.includes("\\")
          ) {
            const candidate = path.join(realTarget.dir, assetName);
            if (fs.existsSync(candidate)) {
              serveBufferOrFileWithRange(req, res, {
                method,
                filePath: candidate,
                contentType: assetName.endsWith(".gz")
                  ? "application/gzip"
                  : "application/octet-stream",
                corruptLastByte: mode === "corrupt_sha256",
                state,
              });
              return;
            }
          }
          sendJson(res, 404, { error: `Real thin component not found: ${assetRest}` });
          return;
        }

        serveBufferOrFileWithRange(req, res, {
          method,
          buffer: gzPayload,
          contentType: "application/gzip",
          corruptLastByte: mode === "corrupt_sha256",
          state,
        });
        return;
      }

      sendJson(res, 404, {
        error: `Mock download origin route not found: ${method} ${pathname}`,
      });
    });

    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => {
        server.off("error", reject);
        resolve();
      });
    });

    const address = server.address();
    const port = typeof address === "object" && address ? address.port : 0;
    baseUrl = `http://127.0.0.1:${port}`;

    ctx.childEnv.TOKEN_MATRIX_DOWNLOAD_BASE_URL = baseUrl;
    const mergedNoProxy = appendLoopbackNoProxy(
      ctx.childEnv.NO_PROXY || process.env.NO_PROXY || ""
    );
    ctx.childEnv.NO_PROXY = mergedNoProxy;
    ctx.childEnv.no_proxy = mergedNoProxy;
    ctx.mockDownloadOrigin = { url: baseUrl, port, state, close };

    return {
      ok: true,
      detail: `已启动本地 Mock 下载源 ${baseUrl} (mode=${mode}, realComponents=${Boolean(realTargets)})`,
    };
  },
};

export const mockGatewayAssertBlock = {
  name: "mock_gateway_assert",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (
      params.minDoctorCalls !== undefined &&
      (!Number.isInteger(params.minDoctorCalls) || params.minDoctorCalls < 0)
    ) {
      errors.push("minDoctorCalls 必须为非负整数");
    }
    if (
      params.maxDoctorCalls !== undefined &&
      (!Number.isInteger(params.maxDoctorCalls) || params.maxDoctorCalls < 0)
    ) {
      errors.push("maxDoctorCalls 必须为非负整数");
    }
    if (params.expectEngines !== undefined) {
      if (
        !Array.isArray(params.expectEngines) ||
        params.expectEngines.some((e) => typeof e !== "string" || !e.trim())
      ) {
        errors.push("expectEngines 必须为非空字符串数组");
      }
    }
    if (
      params.expectProbeWindow !== undefined &&
      typeof params.expectProbeWindow !== "boolean"
    ) {
      errors.push("expectProbeWindow 必须为布尔值");
    }
    if (
      params.forbidProbeWindow !== undefined &&
      typeof params.forbidProbeWindow !== "boolean"
    ) {
      errors.push("forbidProbeWindow 必须为布尔值");
    }
    if (
      params.expectProbeStartRequested !== undefined &&
      typeof params.expectProbeStartRequested !== "boolean"
    ) {
      errors.push("expectProbeStartRequested 必须为布尔值");
    }
    if (params.expectProbeHeaderEngines !== undefined) {
      if (
        !Array.isArray(params.expectProbeHeaderEngines) ||
        params.expectProbeHeaderEngines.some((e) => typeof e !== "string" || !e.trim())
      ) {
        errors.push("expectProbeHeaderEngines 必须为非空字符串数组");
      }
    }
    if (
      params.maxDistinctProbeModelsPerEngine !== undefined &&
      (!Number.isInteger(params.maxDistinctProbeModelsPerEngine) ||
        params.maxDistinctProbeModelsPerEngine <= 0)
    ) {
      errors.push("maxDistinctProbeModelsPerEngine 必须为正整数");
    }
    if (params.forbidProbeModels !== undefined) {
      if (
        !Array.isArray(params.forbidProbeModels) ||
        params.forbidProbeModels.some((m) => typeof m !== "string" || !m.trim())
      ) {
        errors.push("forbidProbeModels 必须为非空字符串数组");
      }
    }
    if (params.expectProbeWindow === true && params.forbidProbeWindow === true) {
      errors.push("expectProbeWindow 与 forbidProbeWindow 不能同时为 true");
    }
    if (
      params.zeroUpstreamLeak !== undefined &&
      typeof params.zeroUpstreamLeak !== "boolean"
    ) {
      errors.push("zeroUpstreamLeak 必须为布尔值");
    }
    if (
      params.whenMockActive !== undefined &&
      typeof params.whenMockActive !== "boolean"
    ) {
      errors.push("whenMockActive 必须为布尔值");
    }
    if (
      params.minReports !== undefined &&
      (!Number.isInteger(params.minReports) || params.minReports < 0)
    ) {
      errors.push("minReports 必须为非负整数");
    }
    if (
      params.expectReportOutcome !== undefined &&
      params.expectReportOutcome !== "success" &&
      params.expectReportOutcome !== "failed"
    ) {
      errors.push('expectReportOutcome 必须为 "success" 或 "failed"');
    }
    if (
      params.expectReportMinProbes !== undefined &&
      (!Number.isInteger(params.expectReportMinProbes) ||
        params.expectReportMinProbes < 0)
    ) {
      errors.push("expectReportMinProbes 必须为非负整数");
    }
    if (
      params.expectReportAiFallback !== undefined &&
      typeof params.expectReportAiFallback !== "boolean"
    ) {
      errors.push("expectReportAiFallback 必须为布尔值");
    }
    if (
      params.minFeedbacks !== undefined &&
      (!Number.isInteger(params.minFeedbacks) || params.minFeedbacks < 0)
    ) {
      errors.push("minFeedbacks 必须为非负整数");
    }
    if (
      params.minDownloadsChecks !== undefined &&
      (!Number.isInteger(params.minDownloadsChecks) || params.minDownloadsChecks < 0)
    ) {
      errors.push("minDownloadsChecks 必须为非负整数");
    }
    if (
      params.minBalanceChecks !== undefined &&
      (!Number.isInteger(params.minBalanceChecks) || params.minBalanceChecks < 0)
    ) {
      errors.push("minBalanceChecks 必须为非负整数");
    }
    if (
      params.minPluginTokenExchanges !== undefined &&
      (!Number.isInteger(params.minPluginTokenExchanges) ||
        params.minPluginTokenExchanges < 0)
    ) {
      errors.push("minPluginTokenExchanges 必须为非负整数");
    }
    if (
      params.minWalletLatestChecks !== undefined &&
      (!Number.isInteger(params.minWalletLatestChecks) ||
        params.minWalletLatestChecks < 0)
    ) {
      errors.push("minWalletLatestChecks 必须为非负整数");
    }
    if (
      params.minWalletBundleHits !== undefined &&
      (!Number.isInteger(params.minWalletBundleHits) ||
        params.minWalletBundleHits < 0)
    ) {
      errors.push("minWalletBundleHits 必须为非负整数");
    }
    if (
      params.expectWalletLatestCheckWhenThin !== undefined &&
      typeof params.expectWalletLatestCheckWhenThin !== "boolean"
    ) {
      errors.push("expectWalletLatestCheckWhenThin 必须为布尔值");
    }
    if (params.expectReportWalletPlugin !== undefined) {
      if (!isPlainObject(params.expectReportWalletPlugin)) {
        errors.push("expectReportWalletPlugin 必须为对象");
      } else {
        const wpRule = params.expectReportWalletPlugin;
        if (wpRule.present !== undefined && typeof wpRule.present !== "boolean") {
          errors.push("expectReportWalletPlugin.present 必须为布尔值");
        }
        if (
          wpRule.source !== undefined &&
          typeof wpRule.source !== "string" &&
          !(
            Array.isArray(wpRule.source) &&
            wpRule.source.length > 0 &&
            wpRule.source.every((s) => typeof s === "string" && s.trim())
          )
        ) {
          errors.push("expectReportWalletPlugin.source 必须为字符串或非空字符串数组");
        }
        if (wpRule.version !== undefined && typeof wpRule.version !== "string") {
          errors.push("expectReportWalletPlugin.version 必须为字符串");
        }
        if (
          wpRule.statusIn !== undefined &&
          !(
            Array.isArray(wpRule.statusIn) &&
            wpRule.statusIn.length > 0 &&
            wpRule.statusIn.every((s) => typeof s === "string" && s.trim())
          )
        ) {
          errors.push("expectReportWalletPlugin.statusIn 必须为非空字符串数组");
        }
        if (
          wpRule.handoffWritten !== undefined &&
          typeof wpRule.handoffWritten !== "boolean"
        ) {
          errors.push("expectReportWalletPlugin.handoffWritten 必须为布尔值");
        }
      }
    }
    if (
      params.minDoctorImageRequests !== undefined &&
      (!Number.isInteger(params.minDoctorImageRequests) ||
        params.minDoctorImageRequests < 0)
    ) {
      errors.push("minDoctorImageRequests 必须为非负整数");
    }
    if (params.expectReportComponentMeta !== undefined) {
      if (!isPlainObject(params.expectReportComponentMeta)) {
        errors.push("expectReportComponentMeta 必须为组件元数据断言对象");
      } else {
        for (const [compId, rule] of Object.entries(params.expectReportComponentMeta)) {
          if (!isPlainObject(rule)) {
            errors.push(`expectReportComponentMeta.${compId} 必须为对象`);
            continue;
          }
          if (rule.installMethod !== undefined && typeof rule.installMethod !== "string") {
            errors.push(`expectReportComponentMeta.${compId}.installMethod 必须为字符串`);
          }
          if (rule.probeOk !== undefined && typeof rule.probeOk !== "boolean") {
            errors.push(`expectReportComponentMeta.${compId}.probeOk 必须为布尔值`);
          }
          if (rule.probeHealedByAi !== undefined && typeof rule.probeHealedByAi !== "boolean") {
            errors.push(`expectReportComponentMeta.${compId}.probeHealedByAi 必须为布尔值`);
          }
          if (rule.versionNot !== undefined && typeof rule.versionNot !== "string") {
            errors.push(`expectReportComponentMeta.${compId}.versionNot 必须为字符串`);
          }
        }
      }
    }
    return errors;
  },
  async run(ctx, params = {}) {
    if (!ctx.mockGateway || !ctx.mockGateway.state) {
      if (params.whenMockActive === true && !ctx.cloudMode) {
        return {
          ok: true,
          skipped: true,
          detail: "非云端 Mock 模式且未启动本地 Mock 网关，跳过 Mock 网关断言",
        };
      }
      return {
        ok: false,
        detail: "ctx.mockGateway 未启动，无法执行 Mock 网关断言",
      };
    }

    const { state, url } = ctx.mockGateway;
    const failures = [];

    if (
      params.minDoctorCalls !== undefined &&
      state.doctorCalls < params.minDoctorCalls
    ) {
      failures.push(
        `doctorCalls=${state.doctorCalls}，低于预期下限 ${params.minDoctorCalls}`
      );
    }

    if (
      params.maxDoctorCalls !== undefined &&
      state.doctorCalls > params.maxDoctorCalls
    ) {
      failures.push(
        `doctorCalls=${state.doctorCalls}，超出预期上限 ${params.maxDoctorCalls}`
      );
    }

    if (Array.isArray(params.expectEngines) && params.expectEngines.length > 0) {
      let cursor = 0;
      for (const expected of params.expectEngines) {
        const idx = state.engineSequence.indexOf(expected, cursor);
        if (idx === -1) {
          failures.push(
            `引擎调用序列 [${state.engineSequence.join(" -> ")}] 未按预期包含 [${params.expectEngines.join(" -> ")}]`
          );
          break;
        }
        cursor = idx + 1;
      }
    }

    if (params.expectProbeStartRequested === true && state.probeWindowStartCount < 1) {
      failures.push("预期至少调用一次 /api/installer/probe/start，但实际次数为 0");
    }

    if (params.expectProbeWindow === true) {
      if (!state.probeWindowOpened || !state.probeWindowClosed) {
        failures.push(
          `预期完整开启并关闭探针窗口，实际 opened=${state.probeWindowOpened}, closed=${state.probeWindowClosed}`
        );
      }
    }

    if (params.forbidProbeWindow === true) {
      if (state.probeWindowOpened || state.probeWindowClosed) {
        failures.push(
          `禁止调用探针窗口，但实际 opened=${state.probeWindowOpened}, closed=${state.probeWindowClosed}`
        );
      }
    }

    const probeReqs = Array.isArray(state.probeRequests) ? state.probeRequests : [];

    if (Array.isArray(params.expectProbeHeaderEngines) && params.expectProbeHeaderEngines.length > 0) {
      for (const engine of params.expectProbeHeaderEngines) {
        const hits = probeReqs.filter((r) => r.engineHint === engine);
        if (hits.length === 0) {
          failures.push(`未观测到 ${engine} 探针请求，无法核验 X-TM-Install-Probe 请求头`);
          continue;
        }
        const missing = hits.filter(
          (r) =>
            !r.hasProbeHeader ||
            (state.lastProbeNonce && r.probeHeaderValue !== state.lastProbeNonce)
        );
        if (missing.length > 0) {
          failures.push(
            `${engine} 存在 ${missing.length}/${hits.length} 次探针请求未携带匹配的 X-TM-Install-Probe 头（预期 ${state.lastProbeNonce || "非空"}）`
          );
        }
      }
    }

    if (params.maxDistinctProbeModelsPerEngine !== undefined) {
      if (probeReqs.length === 0) {
        failures.push("未观测到任何模型探针请求，无法校验单端探针模型数上限");
      } else {
        const modelsByEngine = new Map();
        for (const r of probeReqs) {
          if (!modelsByEngine.has(r.engineHint)) {
            modelsByEngine.set(r.engineHint, new Set());
          }
          modelsByEngine.get(r.engineHint).add(r.model || "<unknown>");
        }
        for (const [engine, modelSet] of modelsByEngine.entries()) {
          if (modelSet.size > params.maxDistinctProbeModelsPerEngine) {
            failures.push(
              `${engine} 探测了 ${modelSet.size} 个不同模型 [${Array.from(modelSet).join(", ")}]，超出上限 ${params.maxDistinctProbeModelsPerEngine}`
            );
          }
        }
      }
    }

    if (Array.isArray(params.forbidProbeModels) && params.forbidProbeModels.length > 0) {
      const forbiddenSet = new Set(params.forbidProbeModels.map((m) => m.toLowerCase()));
      const hitForbidden = Array.from(
        new Set(
          probeReqs
            .map((r) => r.model)
            .filter((m) => m && forbiddenSet.has(m.toLowerCase()))
        )
      );
      if (hitForbidden.length > 0) {
        failures.push(`探测了禁止调用的高成本/旗舰模型: [${hitForbidden.join(", ")}]`);
      }
    }

    if (params.zeroUpstreamLeak === true) {
      const gwEnv = ctx.childEnv?.TOKEN_MATRIX_GATEWAY_URL || "";
      if (!gwEnv.startsWith("http://127.0.0.1:")) {
        failures.push(
          `TOKEN_MATRIX_GATEWAY_URL 未锁定至 127.0.0.1（当前=${gwEnv || "<unset>"}）`
        );
      }
      if (state.mockSite) {
        const siteEnv = ctx.childEnv?.TOKEN_MATRIX_SITE_URL || "";
        if (!siteEnv.startsWith("http://127.0.0.1:")) {
          failures.push(
            `TOKEN_MATRIX_SITE_URL 未锁定至 127.0.0.1（当前=${siteEnv || "<unset>"}）`
          );
        }
      }
    }

    const reports = Array.isArray(state.reports) ? state.reports : [];
    const needReportInspect =
      params.minReports !== undefined ||
      params.expectReportOutcome !== undefined ||
      params.expectReportMinProbes !== undefined ||
      params.expectReportAiFallback !== undefined ||
      params.expectReportComponentMeta !== undefined ||
      params.expectReportWalletPlugin !== undefined;

    if (params.minReports !== undefined && reports.length < params.minReports) {
      failures.push(
        `收到量化安装报告 ${reports.length} 份，低于预期下限 ${params.minReports}`
      );
    }

    if (needReportInspect && reports.length > 0) {
      const latest = reports[reports.length - 1];
      if (!isPlainObject(latest)) {
        failures.push("最新一份量化安装报告不是合法 JSON 对象");
      } else {
        if (typeof latest.reportKey !== "string" || !latest.reportKey.trim()) {
          failures.push("量化安装报告缺少有效 reportKey");
        }
        if (typeof latest.appVersion !== "string" || !latest.appVersion.trim()) {
          failures.push("量化安装报告缺少有效 appVersion");
        }
        if (!isPlainObject(latest.device)) {
          failures.push("量化安装报告缺少 device 对象");
        }
        if (!Array.isArray(latest.components)) {
          failures.push("量化安装报告缺少 components 数组");
        }
        if (!Array.isArray(latest.aiTasks)) {
          failures.push("量化安装报告缺少 aiTasks 数组");
        }
        if (
          params.expectReportOutcome !== undefined &&
          latest.outcome !== params.expectReportOutcome
        ) {
          failures.push(
            `量化安装报告 outcome 应为 "${params.expectReportOutcome}"，实际为 ${JSON.stringify(latest.outcome)}`
          );
        }
        if (
          params.expectReportAiFallback !== undefined &&
          Boolean(latest.aiFallback) !== params.expectReportAiFallback
        ) {
          failures.push(
            `量化安装报告 aiFallback 应为 ${params.expectReportAiFallback}，实际为 ${JSON.stringify(latest.aiFallback)}`
          );
        }
        if (params.expectReportMinProbes !== undefined && Array.isArray(latest.components)) {
          let totalProbes = 0;
          for (const comp of latest.components) {
            if (Array.isArray(comp?.modelProbes)) {
              totalProbes += comp.modelProbes.length;
            }
          }
          if (totalProbes < params.expectReportMinProbes) {
            failures.push(
              `量化安装报告 components[].modelProbes 总数=${totalProbes}，低于预期下限 ${params.expectReportMinProbes}`
            );
          }
        }
        if (isPlainObject(params.expectReportComponentMeta) && Array.isArray(latest.components)) {
          for (const [compId, rule] of Object.entries(params.expectReportComponentMeta)) {
            const comp = latest.components.find((c) => c?.id === compId);
            if (!comp) {
              failures.push(`量化安装报告缺少组件 ${compId}`);
              continue;
            }
            if (rule.installMethod !== undefined && comp.installMethod !== rule.installMethod) {
              failures.push(
                `报告组件 ${compId}.installMethod 应为 "${rule.installMethod}"，实际为 ${JSON.stringify(comp.installMethod)}`
              );
            }
            if (rule.versionNot !== undefined && comp.version === rule.versionNot) {
              failures.push(
                `报告组件 ${compId}.version 未刷新（仍残留旧版本 ${JSON.stringify(comp.version)}）`
              );
            }
            if (rule.probeOk !== undefined || rule.probeHealedByAi !== undefined) {
              const probeGate = Array.isArray(comp.gates)
                ? comp.gates.find((g) => g?.gate === "probe")
                : null;
              if (!probeGate) {
                failures.push(`报告组件 ${compId} 缺少 probe gate`);
              } else {
                if (rule.probeOk !== undefined && Boolean(probeGate.ok) !== rule.probeOk) {
                  failures.push(
                    `报告组件 ${compId} probe gate ok 应为 ${rule.probeOk}，实际为 ${JSON.stringify(probeGate.ok)}`
                  );
                }
                if (
                  rule.probeHealedByAi !== undefined &&
                  Boolean(probeGate.healedByAi) !== rule.probeHealedByAi
                ) {
                  failures.push(
                    `报告组件 ${compId} probe gate healedByAi 应为 ${rule.probeHealedByAi}，实际为 ${JSON.stringify(probeGate.healedByAi)}`
                  );
                }
              }
            }
          }
        }
        if (isPlainObject(params.expectReportWalletPlugin)) {
          const wpRule = params.expectReportWalletPlugin;
          const wp = latest.walletPlugin;
          if (wpRule.present === true && !isPlainObject(wp)) {
            failures.push("量化安装报告缺少 walletPlugin 遥测对象");
          } else if (wpRule.present === false && wp !== undefined && wp !== null) {
            failures.push(`量化安装报告不应包含 walletPlugin，实际为 ${JSON.stringify(wp)}`);
          } else if (isPlainObject(wp)) {
            if (wpRule.source !== undefined) {
              const allowedSources = Array.isArray(wpRule.source)
                ? wpRule.source
                : [wpRule.source];
              if (!allowedSources.includes(wp.source)) {
                failures.push(
                  `报告 walletPlugin.source 应为 ${JSON.stringify(allowedSources)} 之一，实际为 ${JSON.stringify(wp.source)}`
                );
              }
            }
            if (wpRule.version !== undefined && wp.version !== wpRule.version) {
              failures.push(
                `报告 walletPlugin.version 应为 "${wpRule.version}"，实际为 ${JSON.stringify(wp.version)}`
              );
            }
            if (Array.isArray(wpRule.statusIn) && !wpRule.statusIn.includes(wp.status)) {
              failures.push(
                `报告 walletPlugin.status 应为 [${wpRule.statusIn.join(", ")}] 之一，实际为 ${JSON.stringify(wp.status)}`
              );
            }
            if (
              wpRule.handoffWritten !== undefined &&
              Boolean(wp.handoffWritten) !== wpRule.handoffWritten
            ) {
              failures.push(
                `报告 walletPlugin.handoffWritten 应为 ${wpRule.handoffWritten}，实际为 ${JSON.stringify(wp.handoffWritten)}`
              );
            }
          }
        }
        const serializedReport = JSON.stringify(latest);
        const rawLeak = serializedReport.match(/\bsk-[A-Za-z0-9_-]{12,}\b|\bBearer\s+[A-Za-z0-9._-]{12,}\b/i);
        if (
          rawLeak &&
          !rawLeak[0].includes("***") &&
          !/redacted/i.test(rawLeak[0])
        ) {
          failures.push("量化安装报告序列化载荷检出疑似明文密钥泄露");
        }
      }
    } else if (
      reports.length === 0 &&
      (params.expectReportOutcome !== undefined ||
        params.expectReportMinProbes !== undefined ||
        params.expectReportAiFallback !== undefined ||
        params.expectReportComponentMeta !== undefined ||
        params.expectReportWalletPlugin !== undefined)
    ) {
      failures.push("未收到任何 /api/installer/reports 量化安装报告，无法校验报告字段");
    }

    if (params.minFeedbacks !== undefined) {
      const feedbacks = Array.isArray(state.feedbacks) ? state.feedbacks : [];
      if (feedbacks.length < params.minFeedbacks) {
        failures.push(
          `收到用户反馈 ${feedbacks.length} 份，低于预期下限 ${params.minFeedbacks}`
        );
      } else if (feedbacks.length > 0) {
        const latestFb = feedbacks[feedbacks.length - 1];
        const serializedFb = JSON.stringify(latestFb);
        const fbLeak = serializedFb.match(
          /\bsk-[A-Za-z0-9_-]{12,}\b|\bBearer\s+[A-Za-z0-9._-]{12,}\b/i
        );
        if (
          fbLeak &&
          !fbLeak[0].includes("***") &&
          !/redacted/i.test(fbLeak[0])
        ) {
          failures.push("反馈上报载荷检出疑似明文密钥泄露");
        }
      }
    }

    if (
      params.minDownloadsChecks !== undefined &&
      (state.downloadsCheckCount || 0) < params.minDownloadsChecks
    ) {
      failures.push(
        `GET /api/downloads 版本检查调用次数=${state.downloadsCheckCount || 0}，低于预期下限 ${params.minDownloadsChecks}`
      );
    }

    if (
      params.minBalanceChecks !== undefined &&
      (state.balanceCheckCount || 0) < params.minBalanceChecks
    ) {
      failures.push(
        `GET /api/installer/balance 余额校验调用次数=${state.balanceCheckCount || 0}，低于预期下限 ${params.minBalanceChecks}`
      );
    }

    if (
      params.minPluginTokenExchanges !== undefined &&
      (Array.isArray(state.pluginTokenExchanges) ? state.pluginTokenExchanges.length : 0) <
        params.minPluginTokenExchanges
    ) {
      const actual = Array.isArray(state.pluginTokenExchanges)
        ? state.pluginTokenExchanges.length
        : 0;
      failures.push(
        `POST /api/plugin/oauth/exchange-installer 换发调用次数=${actual}，低于预期下限 ${params.minPluginTokenExchanges}`
      );
    }

    if (
      params.minWalletLatestChecks !== undefined &&
      (state.walletLatestChecks || 0) < params.minWalletLatestChecks
    ) {
      failures.push(
        `GET /api/downloads/orca-wallet/latest 调用次数=${state.walletLatestChecks || 0}，低于预期下限 ${params.minWalletLatestChecks}`
      );
    }

    if (
      params.expectWalletLatestCheckWhenThin === true &&
      Boolean(ctx.componentsDir) &&
      (state.walletLatestChecks || 0) < 1
    ) {
      failures.push(
        `Thin 瘦包模式下预期至少调用一次 GET /api/downloads/orca-wallet/latest，实际次数为 ${state.walletLatestChecks || 0}`
      );
    }

    if (
      params.minWalletBundleHits !== undefined &&
      (Array.isArray(state.walletBundleHits) ? state.walletBundleHits.length : 0) <
        params.minWalletBundleHits
    ) {
      const actual = Array.isArray(state.walletBundleHits)
        ? state.walletBundleHits.length
        : 0;
      failures.push(
        `GET /api/downloads/orca-wallet/bundle/:version 调用次数=${actual}，低于预期下限 ${params.minWalletBundleHits}`
      );
    }

    if (
      params.minDoctorImageRequests !== undefined &&
      (state.doctorImageHits || 0) < params.minDoctorImageRequests
    ) {
      failures.push(
        `携带多模态截图的 AI Doctor 请求数=${state.doctorImageHits || 0}，低于预期下限 ${params.minDoctorImageRequests}`
      );
    }

    if (failures.length > 0) {
      return {
        ok: false,
        detail: `Mock 网关断言失败 (${url}): ${failures.join("；")}`,
      };
    }

    return {
      ok: true,
      detail: `Mock 网关断言通过 (${url}，requests=${state.requests.length}，reports=${reports.length}，doctorCalls=${state.doctorCalls}，engines=[${state.engineSequence.join(",")}])`,
    };
  },
};

function sha256FileHexSync(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

export const mockDownloadAssertBlock = {
  name: "mock_download_assert",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (
      params.minFallbackHits !== undefined &&
      (!Number.isInteger(params.minFallbackHits) || params.minFallbackHits < 0)
    ) {
      errors.push("minFallbackHits 必须为非负整数");
    }
    if (
      params.minRangeRequests !== undefined &&
      (!Number.isInteger(params.minRangeRequests) || params.minRangeRequests < 0)
    ) {
      errors.push("minRangeRequests 必须为非负整数");
    }
    if (
      params.expectCorruptCacheReplaced !== undefined &&
      typeof params.expectCorruptCacheReplaced !== "boolean"
    ) {
      errors.push("expectCorruptCacheReplaced 必须为布尔值");
    }
    if (
      params.expectZeroAssetDownloadsOnRepeat !== undefined &&
      typeof params.expectZeroAssetDownloadsOnRepeat !== "boolean"
    ) {
      errors.push("expectZeroAssetDownloadsOnRepeat 必须为布尔值");
    }
    if (
      params.maxHeadHits !== undefined &&
      (!Number.isInteger(params.maxHeadHits) || params.maxHeadHits < 0)
    ) {
      errors.push("maxHeadHits 必须为非负整数");
    }
    if (
      params.minStreamDropsRecovered !== undefined &&
      (!Number.isInteger(params.minStreamDropsRecovered) || params.minStreamDropsRecovered < 0)
    ) {
      errors.push("minStreamDropsRecovered 必须为非负整数");
    }
    const hasAny =
      params.minFallbackHits !== undefined ||
      params.minRangeRequests !== undefined ||
      params.expectCorruptCacheReplaced !== undefined ||
      params.expectZeroAssetDownloadsOnRepeat !== undefined ||
      params.maxHeadHits !== undefined ||
      params.minStreamDropsRecovered !== undefined;
    if (!hasAny) {
      errors.push(
        "minFallbackHits / minRangeRequests / expectCorruptCacheReplaced / expectZeroAssetDownloadsOnRepeat / maxHeadHits / minStreamDropsRecovered 至少需提供一项"
      );
    }
    return errors;
  },
  async run(ctx, params = {}) {
    if (!ctx.mockDownloadOrigin || !ctx.mockDownloadOrigin.state) {
      return {
        ok: false,
        detail: "ctx.mockDownloadOrigin 未启动，无法执行 Mock 下载源断言",
      };
    }

    const { state, url } = ctx.mockDownloadOrigin;
    const failures = [];

    if (
      params.minFallbackHits !== undefined &&
      state.fallbackHits < params.minFallbackHits
    ) {
      failures.push(
        `备用源回退命中次数 fallbackHits=${state.fallbackHits}，低于预期下限 ${params.minFallbackHits}`
      );
    }

    if (
      params.minRangeRequests !== undefined &&
      state.rangeRequestCount < params.minRangeRequests
    ) {
      failures.push(
        `Range 分片请求次数 rangeRequestCount=${state.rangeRequestCount}，低于预期下限 ${params.minRangeRequests}`
      );
    }

    if (
      params.maxHeadHits !== undefined &&
      (state.headHits || 0) > params.maxHeadHits
    ) {
      failures.push(
        `COS 探测发出了 ${state.headHits || 0} 次 HEAD 请求，超出上限 ${params.maxHeadHits}（应改用 GET Range: bytes=0-0）`
      );
    }

    if (
      params.minStreamDropsRecovered !== undefined &&
      (state.streamDropCount || 0) < params.minStreamDropsRecovered
    ) {
      failures.push(
        `触发并恢复的中途断流次数 streamDropCount=${state.streamDropCount || 0}，低于预期下限 ${params.minStreamDropsRecovered}`
      );
    }

    if (params.expectCorruptCacheReplaced === true) {
      const preloaded = Array.isArray(ctx.preloadedCorruptFiles)
        ? ctx.preloadedCorruptFiles
        : [];
      if (preloaded.length === 0) {
        failures.push(
          "未按真实 <sha256>/<filename> 预埋任何损坏缓存文件（缺少 thin componentsDir 或目标组件清单）"
        );
      } else {
        for (const entry of preloaded) {
          if (!fs.existsSync(entry.path)) {
            failures.push(`预埋损坏缓存文件在安装后缺失: ${entry.component} (${entry.path})`);
            continue;
          }
          const actualSha = sha256FileHexSync(entry.path);
          if (actualSha === entry.corruptSha256) {
            failures.push(
              `组件 ${entry.component} 缓存仍为预埋的损坏占位字节，未触发 SHA-256 拦截重下 (${entry.path})`
            );
          } else if (actualSha !== entry.expectedSha256) {
            failures.push(
              `组件 ${entry.component} 重下后缓存 SHA-256 不匹配: 预期 ${entry.expectedSha256}，实际 ${actualSha}`
            );
          }
        }
      }
    }

    if (params.expectZeroAssetDownloadsOnRepeat === true) {
      if (
        state.completedRuns < 2 ||
        !Number.isInteger(state.assetHitsAfterFirstRun)
      ) {
        failures.push(
          `未完成至少 2 轮安装执行（completedRuns=${state.completedRuns}），无法校验二次重装零流量复用`
        );
      } else if (state.assetHitsAfterFirstRun <= 0) {
        failures.push(
          "首轮安装期间未产生任何 /assets/ 组件下载请求，无法证明缓存是从首轮建立的"
        );
      } else {
        const repeatHits = state.assetDownloadHits - state.assetHitsAfterFirstRun;
        if (repeatHits !== 0) {
          failures.push(
            `第 2 轮安装仍产生了 ${repeatHits} 次 /assets/ 下载请求（首轮=${state.assetHitsAfterFirstRun}，累计=${state.assetDownloadHits}），未命中本地缓存零流量复用`
          );
        }
      }
    }

    if (failures.length > 0) {
      return {
        ok: false,
        detail: `Mock 下载源断言失败 (${url}): ${failures.join("；")}`,
      };
    }

    return {
      ok: true,
      detail: `Mock 下载源断言通过 (${url}，fallbackHits=${state.fallbackHits}，assetHits=${state.assetDownloadHits}，firstRun=${state.assetHitsAfterFirstRun ?? "n/a"}，runs=${state.completedRuns})`,
    };
  },
};

export const mockServerBlocks = [
  startMockGatewayBlock,
  startMockDownloadOriginBlock,
  mockGatewayAssertBlock,
  mockDownloadAssertBlock,
];
