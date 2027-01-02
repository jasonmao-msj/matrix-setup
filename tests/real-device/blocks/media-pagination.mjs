import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";

// 模拟经典目录中途恢复。所有请求在同一 MCP 会话中顺序执行。
const pages = [1, 2, 1, 2];
const models = Array.from({ length: 9 }, (_, i) => ({
  id: "xj-test-" + i, kind: "image", family: "xj", unit: "per_image",
  x_capability: "image", x_spec: { capability: "image" }, price_cny: 1,
  operations: ["generate"], default_wallet_only: true, estimated: false, sellable: true,
  endpoints: { quote: "/api/v1/media/quote", generate: "/api/v1/media/images" },
}));

export function paginationMatches(output) {
  const replies = output.trim().split("\n").map((line) => JSON.parse(line));
  if (replies.length !== pages.length || replies.some((r, i) => r.id !== i)) return false;
  const [first, changed, again, last] = replies.map((r) => r.result);
  if (!changed.isError || !changed.content[0].text.includes("第 1 页")) return false;
  if ([first, again, last].some((r) => r.isError)) return false;
  const [a, b, c] = [first, again, last].map((r) => JSON.parse(r.content[0].text));
  const expected = ["classic", ...models.map((m) => m.id)];
  const ids = [...b.models, ...c.models].map(([id]) => id);
  return a.count === 9 && a.next_page === 2 && b.count === 10 && b.next_page === 2
    && c.count === 10 && !c.next_page && ids.length === expected.length
    && ids.every((id, i) => id === expected[i]);
}

export const mediaPaginationBlock = {
  name: "media_pagination_assert",
  phases: ["verifyAuto"],
  validate: (params) => Object.keys(params).length ? ["不接受参数"] : [],
  async run(ctx) {
    const home = await mkdtemp(path.join(os.tmpdir(), "tm-pagination-"));
    let site = 0, account = 0, unexpected = 0;
    const server = createServer((req, res) => {
      res.setHeader("content-type", "application/json");
      if (req.method === "GET" && req.url === "/api/media-pricing" && !req.headers.authorization) {
        if (++site === 1) res.statusCode = 503;
        return res.end(JSON.stringify({ items: [{ model: "classic", kind: "image" }] }));
      }
      if (req.method === "GET" && req.url === "/api/v1/media/models" && req.headers.authorization) {
        account++;
        return res.end(JSON.stringify({ data: models }));
      }
      unexpected++;
      res.writeHead(403).end();
    });
    try {
      server.listen(0, "127.0.0.1");
      await once(server, "listening");
      const url = "http://127.0.0.1:" + server.address().port;
      const binary = path.join(ctx.managedBinDir, ctx.isWindows ? "tm-media.exe" : "tm-media");
      const proc = promisify(execFile)(binary, ["serve"], {
        cwd: home, windowsHide: true, timeout: 15000,
        env: {
          SystemRoot: process.env.SystemRoot, TM_MEDIA_HOME: home, HOME: home, USERPROFILE: home,
          TM_MEDIA_GATEWAY_URL: url, TM_MEDIA_SITE_URL: url, TM_MEDIA_API_KEY: "fixture-only",
          TM_MEDIA_FORCE_V1: "1",
        },
      });
      proc.child.stdin.on("error", () => {}); // 启动失败由 execFile 报告
      proc.child.stdin.end(pages.map((page, id) => JSON.stringify({
        jsonrpc: "2.0", id, method: "tools/call", params: {
          name: "media", arguments: { action: "list", page },
        },
      })).join("\n") + "\n");
      const { stdout } = await proc;
      const ok = !unexpected && site === pages.length && account === pages.length
        && paginationMatches(stdout);
      return { ok, detail: ok ? "目录变化已拦截，重查后十项完整且无重复" : "目录变化时翻页校验失败" };
    } catch {
      return { ok: false, detail: "本地媒体分页模拟或 MCP 进程运行失败" };
    } finally {
      server.close();
      server.closeAllConnections();
      await rm(home, { recursive: true, force: true });
    }
  },
};
