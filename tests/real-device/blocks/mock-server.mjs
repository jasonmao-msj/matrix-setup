import crypto from "node:crypto";
import http from "node:http";
import zlib from "node:zlib";

const VALID_GATEWAY_BEHAVIORS = new Set([
  "doctor_noop_lie_success",
  "codex_401_fallback_claude",
  "hang_timeout",
  "probe_ok",
]);

const VALID_DOWNLOAD_MODES = new Set([
  "cos_timeout_fallback_upstream",
  "corrupt_sha256",
  "range_resume",
]);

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
    ],
  },
};

function readRequestBody(req, maxBytes = 2 * 1024 * 1024) {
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
    const respObj = {
      id: "resp_mock_0001",
      object: "response",
      status: "completed",
      model,
      output: [
        {
          id: "msg_mock_0001",
          type: "message",
          status: "completed",
          role: "assistant",
          content: [{ type: "output_text", text: replyText }],
        },
      ],
      output_text: replyText,
    };
    if (isStream) {
      res.writeHead(200, {
        "content-type": "text/event-stream; charset=utf-8",
        "cache-control": "no-cache",
        connection: "close",
      });
      res.write(
        `event: response.created\ndata: ${JSON.stringify({ type: "response.created", response: { id: respObj.id, status: "in_progress", model } })}\n\n`
      );
      res.write(
        `event: response.output_text.delta\ndata: ${JSON.stringify({ type: "response.output_text.delta", delta: replyText })}\n\n`
      );
      res.write(
        `event: response.output_text.done\ndata: ${JSON.stringify({ type: "response.output_text.done", text: replyText })}\n\n`
      );
      res.write(
        `event: response.completed\ndata: ${JSON.stringify({ type: "response.completed", response: respObj })}\n\n`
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
        `event: message_start\ndata: ${JSON.stringify({ type: "message_start", message: { ...msgObj, content: [], stop_reason: null } })}\n\n`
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

function classifyEngineByPath(pathname) {
  if (pathname === "/v1/responses" || pathname === "/v1/chat/completions") {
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

    const state = {
      behavior,
      mockSite,
      requests: [],
      probeWindowOpened: false,
      probeWindowClosed: false,
      probeWindowStartCount: 0,
      probeWindowFinishCount: 0,
      doctorCalls: 0,
      engineSequence: [],
      reports: [],
      feedbacks: [],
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

        const engineHint = classifyEngineByPath(pathname);
        const hasProbeHeader = Boolean(req.headers["x-tm-install-probe"]);
        const isProbe =
          engineHint !== null &&
          (hasProbeHeader ||
            rawBody.includes("tmprobe-") ||
            rawBody.includes("tm-probe-") ||
            rawBody.includes("Reply with only OK-") ||
            rawBody.includes("TM_OK_"));

        const hasDoctorMarker =
          /FaultContext|REPAIR_SKILL|managed_bin_dir|doctor|AI 修复|修复规范|故障上下文/i.test(
            rawBody
          );
        const isDoctor =
          engineHint !== null &&
          !isProbe &&
          (hasDoctorMarker || behavior !== "probe_ok");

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

        // 1. Model catalog
        if (method === "GET" && pathname === "/v1/models") {
          sendJson(res, 200, { object: "list", data: MOCK_MODELS_CATALOG });
          return;
        }

        // 2. Optional mock site routes
        if (mockSite) {
          if (method === "GET" && pathname === "/api/installer/config") {
            sendJson(res, 200, MOCK_SITE_CONFIG);
            return;
          }
          if (method === "POST" && pathname === "/api/installer/probe/start") {
            state.probeWindowOpened = true;
            state.probeWindowStartCount += 1;
            sendJson(res, 200, {
              eligible: true,
              sessionId: `mock-probe-session-${state.probeWindowStartCount}`,
              nonce: "tmprobe-mock-0001",
              expiresAt: new Date(Date.now() + 300_000).toISOString(),
            });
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
            sendJson(res, 200, { id: "550e8400-e29b-41d4-a716-446655440000" });
            return;
          }
        }

        // 3. Model inference routes (Codex / Claude / Agy)
        if (method === "POST" && engineHint !== null) {
          if (isProbe) {
            const challenge = extractProbeChallenge(rawBody);
            sendProtocolReply(res, pathname, parsedBody, challenge, urlObj);
            return;
          }

          if (isDoctor) {
            state.doctorCalls += 1;
            state.engineSequence.push(engineHint);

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
              sendProtocolReply(
                res,
                pathname,
                parsedBody,
                "已通过顺位备用引擎完成处理",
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

    ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL = url;
    if (mockSite) {
      ctx.childEnv.TOKEN_MATRIX_SITE_URL = url;
    }

    ctx.mockGateway = { url, port, state, close };

    return {
      ok: true,
      detail: `已启动本地 Mock 网关 ${url} (behavior=${behavior}, mockSite=${mockSite})`,
    };
  },
};

export const startMockDownloadOriginBlock = {
  name: "start_mock_download_origin",
  phases: ["setup"],
  validate(params = {}) {
    if (
      typeof params.mode !== "string" ||
      !VALID_DOWNLOAD_MODES.has(params.mode)
    ) {
      return [
        `mode 必须为 ${Array.from(VALID_DOWNLOAD_MODES).join(" | ")} 之一`,
      ];
    }
    return [];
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
    // Build a deterministic 16 KiB raw payload so Range requests span multiple chunks
    const rawPayload = Buffer.alloc(16 * 1024);
    for (let i = 0; i < rawPayload.length; i += 1) {
      rawPayload[i] = (i * 31 + 17) & 0xff;
    }
    const gzPayload = zlib.gzipSync(rawPayload);
    const corruptGzPayload = Buffer.from(gzPayload);
    corruptGzPayload[corruptGzPayload.length - 1] ^= 0x01;

    const rawSha256 = crypto.createHash("sha256").update(rawPayload).digest("hex");
    const compressedSha256 = crypto
      .createHash("sha256")
      .update(gzPayload)
      .digest("hex");

    const state = {
      mode,
      requests: [],
      rangeRequestCount: 0,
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
        const urls =
          mode === "cos_timeout_fallback_upstream"
            ? [
                `${baseUrl}/assets/cos-primary-fail.bin.gz`,
                `${baseUrl}/assets/upstream-fallback.bin.gz`,
              ]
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
          target: pathname.slice("/api/downloads/components/".length),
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
        (method === "GET" || method === "HEAD") &&
        pathname.startsWith("/assets/")
      ) {
        const assetName = pathname.slice("/assets/".length);
        if (
          mode === "cos_timeout_fallback_upstream" &&
          assetName.includes("cos-primary-fail")
        ) {
          sendJson(res, 504, {
            error: "Mock primary COS mirror timed out",
          });
          return;
        }
        if (
          mode === "cos_timeout_fallback_upstream" &&
          assetName.includes("upstream-fallback")
        ) {
          state.fallbackHits += 1;
        }

        const bodyBuf = mode === "corrupt_sha256" ? corruptGzPayload : gzPayload;
        const rangeHeader = req.headers.range;

        if (typeof rangeHeader === "string" && rangeHeader.trim()) {
          const match = rangeHeader.trim().match(/^bytes=(\d+)-(\d*)$/i);
          if (!match) {
            res.writeHead(416, {
              "content-range": `bytes */${bodyBuf.length}`,
              "accept-ranges": "bytes",
              connection: "close",
            });
            res.end();
            return;
          }
          const start = Number.parseInt(match[1], 10);
          const end = match[2]
            ? Math.min(Number.parseInt(match[2], 10), bodyBuf.length - 1)
            : bodyBuf.length - 1;
          if (
            !Number.isFinite(start) ||
            !Number.isFinite(end) ||
            start >= bodyBuf.length ||
            start > end
          ) {
            res.writeHead(416, {
              "content-range": `bytes */${bodyBuf.length}`,
              "accept-ranges": "bytes",
              connection: "close",
            });
            res.end();
            return;
          }
          state.rangeRequestCount += 1;
          const slice = bodyBuf.subarray(start, end + 1);
          res.writeHead(206, {
            "content-type": "application/gzip",
            "accept-ranges": "bytes",
            "content-range": `bytes ${start}-${end}/${bodyBuf.length}`,
            "content-length": slice.length,
            connection: "close",
          });
          res.end(method === "HEAD" ? undefined : slice);
          return;
        }

        res.writeHead(200, {
          "content-type": "application/gzip",
          "accept-ranges": "bytes",
          "content-length": bodyBuf.length,
          connection: "close",
        });
        res.end(method === "HEAD" ? undefined : bodyBuf);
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
    ctx.mockDownloadOrigin = { url: baseUrl, port, state, close };

    return {
      ok: true,
      detail: `已启动本地 Mock 下载源 ${baseUrl} (mode=${mode}, rawSha256=${rawSha256.slice(0, 12)}...)`,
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
    if (params.expectProbeWindow === true && params.forbidProbeWindow === true) {
      errors.push("expectProbeWindow 与 forbidProbeWindow 不能同时为 true");
    }
    if (
      params.zeroUpstreamLeak !== undefined &&
      typeof params.zeroUpstreamLeak !== "boolean"
    ) {
      errors.push("zeroUpstreamLeak 必须为布尔值");
    }
    return errors;
  },
  async run(ctx, params = {}) {
    if (!ctx.mockGateway || !ctx.mockGateway.state) {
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

    if (failures.length > 0) {
      return {
        ok: false,
        detail: `Mock 网关断言失败 (${url}): ${failures.join("；")}`,
      };
    }

    return {
      ok: true,
      detail: `Mock 网关断言通过 (${url}，requests=${state.requests.length}，doctorCalls=${state.doctorCalls}，engines=[${state.engineSequence.join(",")}])`,
    };
  },
};

export const mockServerBlocks = [
  startMockGatewayBlock,
  startMockDownloadOriginBlock,
  mockGatewayAssertBlock,
];
