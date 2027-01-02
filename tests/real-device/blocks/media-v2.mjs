import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:http";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";

const TINY_PNG = Buffer.from([
  0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d,
  0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
  0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xde,
]);

const EXPECTED_TOOLS = ["media_catalog", "media_generate", "media_status"];

export function v2McpFlowMatches(output) {
  const lines = output.trim().split("\n").filter(Boolean);
  if (lines.length !== 4) return false;
  const replies = lines.map((line) => JSON.parse(line));
  if (replies.some((r, i) => r.id !== i + 1)) return false;

  const [initRes, listRes, aliasRes, genRes] = replies.map((r) => r.result);
  if (!initRes || typeof initRes.instructions !== "string") return false;
  const tools = listRes?.tools;
  if (!Array.isArray(tools) || tools.length !== EXPECTED_TOOLS.length) return false;
  if (!EXPECTED_TOOLS.every((name, idx) => tools[idx]?.name === name)) return false;

  const totalChars = Array.from(initRes.instructions).length + Array.from(JSON.stringify(tools)).length;
  if (totalChars >= 5500) return false;

  if (!aliasRes || aliasRes.isError) return false;
  const aliasData = JSON.parse(aliasRes.content?.[0]?.text || "{}");
  if (!Array.isArray(aliasData.models) || aliasData.models[0]?.model !== "demo-image-pro") {
    return false;
  }

  if (!genRes || genRes.isError) return false;
  const genData = JSON.parse(genRes.content?.[0]?.text || "{}");
  if (genData.status !== "succeeded" || genData.short_ref !== "#M8A2F9") return false;
  if (typeof genData.output_path !== "string" || !genData.output_path.includes("TokenMatrix")) {
    return false;
  }
  return typeof genData.markdown === "string" && genData.markdown.includes("file://");
}

export function v2BlackboxMatches(ndjsonText, expectedShortRef, expectedDownloadHost, forbiddenTokens = []) {
  if (typeof ndjsonText !== "string" || !ndjsonText.trim()) return false;
  for (const token of forbiddenTokens) {
    if (token && ndjsonText.includes(token)) return false;
  }
  const lines = ndjsonText.trim().split("\n").filter(Boolean);
  if (lines.length < 2) return false;
  const events = [];
  for (const line of lines) {
    try {
      const ev = JSON.parse(line);
      if (ev.v !== 1 || typeof ev.ts !== "string" || typeof ev.tool !== "string") return false;
      if ("prompt" in ev || "text" in ev || "negative_prompt" in ev) return false;
      events.push(ev);
    } catch {
      return false;
    }
  }
  return events.some(
    (e) =>
      e.tool === "media_generate" &&
      e.ok === true &&
      e.short_ref === expectedShortRef &&
      e.download_host === expectedDownloadHost
  );
}

export const mediaV2Block = {
  name: "media_v2_mcp_assert",
  phases: ["verifyAuto"],
  validate: (params) => (Object.keys(params).length ? ["不接受参数"] : []),
  async run(ctx) {
    const home = await mkdtemp(path.join(os.tmpdir(), "tm-media-v2-"));
    let edgeHits = 0;
    let edgeLeakedHeader = false;
    let sawIdempotencyKey = false;
    let unexpected = 0;

    const edgeServer = createServer((req, res) => {
      edgeHits += 1;
      for (const k of Object.keys(req.headers)) {
        const lower = k.toLowerCase();
        if (lower === "authorization" || lower === "x-api-key" || lower.startsWith("x-tm-")) {
          edgeLeakedHeader = true;
        }
      }
      if (req.method === "GET" && req.url?.startsWith("/out/demo.png")) {
        res.writeHead(200, { "content-type": "image/png", "content-length": String(TINY_PNG.length) });
        return res.end(TINY_PNG);
      }
      unexpected += 1;
      res.writeHead(404).end();
    });

    const gatewayServer = createServer((req, res) => {
      if (req.headers.authorization !== "Bearer fixture-only") {
        unexpected += 1;
        res.writeHead(401).end();
        return;
      }
      if (req.method === "GET" && req.url?.startsWith("/v2/media/catalog")) {
        res.writeHead(200, { "content-type": "application/json" });
        return res.end(JSON.stringify({
          schema_version: "2.0",
          models: [{ model: "demo-image-pro", display_name: "Demo Image Pro", modality: "image" }],
        }));
      }
      if (req.method === "POST" && req.url === "/v2/media/jobs") {
        const ik = req.headers["idempotency-key"];
        if (typeof ik === "string" && ik.length >= 8) sawIdempotencyKey = true;
        res.writeHead(200, { "content-type": "application/json" });
        return res.end(JSON.stringify({
          job_id: "mj_01DEMOIMAGE",
          short_ref: "M8A2F9",
          model: "demo-image-pro",
          modality: "image",
          status: "succeeded",
          artifacts: [{
            index: 0,
            role: "primary",
            modality: "image",
            mime_type: "image/png",
            download_url: "/v2/media/jobs/mj_01DEMOIMAGE/artifacts/0",
          }],
          billing: { currency: "CNY", charged_cny: "0.1200" },
        }));
      }
      if (req.method === "GET" && req.url === "/v2/media/jobs/mj_01DEMOIMAGE/artifacts/0") {
        const edgeAddr = edgeServer.address();
        res.writeHead(302, { Location: `http://127.0.0.1:${edgeAddr.port}/out/demo.png?exp=9999` });
        return res.end();
      }
      unexpected += 1;
      res.writeHead(404).end();
    });

    try {
      edgeServer.listen(0, "127.0.0.1");
      gatewayServer.listen(0, "127.0.0.1");
      await Promise.all([once(edgeServer, "listening"), once(gatewayServer, "listening")]);

      const gwUrl = `http://127.0.0.1:${gatewayServer.address().port}`;
      const edgeHost = `127.0.0.1:${edgeServer.address().port}`;
      const binary = path.join(ctx.managedBinDir, ctx.isWindows ? "tm-media.exe" : "tm-media");
      const proc = promisify(execFile)(binary, ["serve"], {
        cwd: home,
        windowsHide: true,
        timeout: 15000,
        env: {
          SystemRoot: process.env.SystemRoot,
          TM_MEDIA_HOME: home,
          HOME: home,
          USERPROFILE: home,
          TM_MEDIA_GATEWAY_URL: gwUrl,
          TM_MEDIA_SITE_URL: gwUrl,
          TM_MEDIA_API_KEY: "fixture-only",
          TM_MEDIA_ALLOWED_DOWNLOAD_HOST: edgeHost,
        },
      });
      proc.child.stdin.on("error", () => {});
      const requests = [
        { jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18" } },
        { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} },
        { jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "media", arguments: { action: "list" } } },
        { jsonrpc: "2.0", id: 4, method: "tools/call", params: { name: "media_generate", arguments: { prompt: "lantern" } } },
      ];
      proc.child.stdin.end(requests.map((r) => JSON.stringify(r)).join("\n") + "\n");
      const { stdout } = await proc;

      const parsedOk = v2McpFlowMatches(stdout);
      let fileOk = false;
      if (parsedOk) {
        const genLine = stdout.trim().split("\n")[3];
        const genData = JSON.parse(JSON.parse(genLine).result.content[0].text);
        const savedBuf = await readFile(genData.output_path);
        fileOk = savedBuf.equals(TINY_PNG);
      }

      const blackboxPath = path.join(home, ".token-matrix", "blackbox", "tm-media.ndjson");
      let blackboxOk = false;
      try {
        const bbRaw = await readFile(blackboxPath, "utf8");
        blackboxOk = v2BlackboxMatches(bbRaw, "M8A2F9", edgeHost, ["lantern", "fixture-only", home]);
      } catch {
        blackboxOk = false;
      }

      const ok = !unexpected && sawIdempotencyKey && edgeHits === 1 && !edgeLeakedHeader && parsedOk && fileOk && blackboxOk;
      return {
        ok,
        detail: ok
          ? "tm-media v0.7.0 3 工具 Schema、隐藏 media 别名、Idempotency-Key、零泄漏 302 边缘落盘与脱敏黑匣子全部通过"
          : `tm-media v2 验收失败 (unexpected=${unexpected}, idemp=${sawIdempotencyKey}, edgeHits=${edgeHits}, leaked=${edgeLeakedHeader}, parsedOk=${parsedOk}, fileOk=${fileOk}, blackboxOk=${blackboxOk})`,
      };
    } catch {
      return { ok: false, detail: "本地 v2 多模态模拟或 tm-media MCP 进程运行失败" };
    } finally {
      edgeServer.close();
      edgeServer.closeAllConnections();
      gatewayServer.close();
      gatewayServer.closeAllConnections();
      await rm(home, { recursive: true, force: true });
    }
  },
};
