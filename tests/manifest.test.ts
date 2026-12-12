import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));

test("bundle-catalog.json 覆盖全部 6 个目标平台与 5 大核心原生组件", async () => {
  const raw = await readFile(join(root, "scripts/bundle-catalog.json"), "utf8");
  const catalog = JSON.parse(raw);
  const expectedTargets = [
    "windows-x64",
    "windows-arm64",
    "macos-arm64",
    "macos-x64",
    "linux-x64",
    "linux-arm64",
  ];
  const expectedComponents = ["ccswitch", "orca", "codex", "claude", "agy"];

  assert.deepEqual(Object.keys(catalog.components), expectedComponents);
  for (const compId of expectedComponents) {
    const comp = catalog.components[compId];
    for (const target of expectedTargets) {
      const entry = comp.targets[target];
      assert.ok(entry, `缺少 ${compId} -> ${target}`);
      assert.match(entry.sha256, /^[0-9a-f]{64}$/, `${compId} (${target}) SHA-256 格式无效`);
      assert.match(entry.url, /^https:\/\//, `${compId} (${target}) 必须使用 HTTPS 地址`);
    }
  }
});
