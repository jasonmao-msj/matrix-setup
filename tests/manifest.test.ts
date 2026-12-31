import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));

test("bundle-catalog.json 覆盖全部 6 个目标平台与 6 大核心原生组件且归档成员配置有效", async () => {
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
  const expectedComponents = ["ccswitch", "orca", "codex", "claude", "agy", "grok"];

  assert.deepEqual(Object.keys(catalog.components), expectedComponents);
  for (const compId of expectedComponents) {
    const comp = catalog.components[compId];
    for (const target of expectedTargets) {
      const entry = comp.targets[target];
      assert.ok(entry, `缺少 ${compId} -> ${target}`);
      assert.match(entry.sha256, /^[0-9a-f]{64}$/, `${compId} (${target}) SHA-256 格式无效`);
      assert.match(entry.url, /^https:\/\//, `${compId} (${target}) 必须使用 HTTPS 地址`);
      if (entry.format === "archive_binary") {
        assert.ok(
          typeof entry.archiveMember === "string" && entry.archiveMember.length > 0,
          `${compId} (${target}) archive_binary 必须指定 archiveMember`
        );
      }
    }
  }

  // 防回归：Antigravity CLI 在 macOS / Linux tar.gz 中的归档成员名为 antigravity，落盘名为 agy
  for (const unixTarget of ["macos-arm64", "macos-x64", "linux-x64", "linux-arm64"]) {
    assert.equal(catalog.components.agy.targets[unixTarget].archiveMember, "antigravity");
    assert.equal(catalog.components.agy.targets[unixTarget].filename, "agy");
  }

  // 防回归：全部 6 个平台的 Codex CLI 均消费 OpenAI 官方完整包 codex-package-<target>.tar.gz，不再手工维护伴生文件白名单
  for (const target of expectedTargets) {
    const entry = catalog.components.codex.targets[target];
    assert.equal(entry.format, "codex_package", `${target} 必须使用官方 codex_package 完整包`);
    assert.equal(entry.filename, "codex-package.tar.gz");
    assert.match(entry.url, /^https:\/\/.*\/codex-package-.*\.tar\.gz$/);
    assert.equal(entry.extraMembers, undefined, `${target} 不应再保留手工 extraMembers 白名单`);
    assert.equal(entry.extraArchives, undefined, `${target} 不应再保留手工 extraArchives 白名单`);
  }

  // 防回归：全部 6 个平台的 Grok Build CLI 均使用 x.ai 官方 gzip 原生单文件分发格式 gz_binary
  for (const target of expectedTargets) {
    const entry = catalog.components.grok.targets[target];
    assert.equal(entry.format, "gz_binary", `${target} Grok Build 必须使用 gz_binary`);
    assert.equal(entry.filename, target.startsWith("windows-") ? "grok.exe" : "grok");
    assert.match(entry.url, /^https:\/\/.*\.gz$/);
  }
});

test("prepare-bundle.mjs --stub 可为 Windows x64 生成完整离线清单", async () => {
  const res = spawnSync(
    process.execPath,
    [join(root, "scripts/prepare-bundle.mjs"), "--stub", "--target", "windows-x64"],
    { encoding: "utf8" }
  );
  assert.equal(res.status, 0, res.stderr);

  const manifestPath = join(root, "src-tauri/resources/bundle/bundle-manifest.json");
  assert.ok(existsSync(manifestPath));
  const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
  assert.equal(manifest.target, "windows-x64");
  assert.equal(manifest.stub, true);
  assert.equal(manifest.components.ccswitch.format, "msi");
  assert.equal(manifest.components.orca.format, "nsis");
  assert.equal(manifest.components.codex.format, "codex_package");
  assert.equal(manifest.components.codex.filename, "codex-package.tar.gz");
  assert.equal(manifest.components.codex.companions, undefined);
  assert.equal(manifest.components.grok.format, "binary");
  assert.equal(manifest.components.grok.filename, "grok.exe");
  assert.ok(existsSync(join(root, "src-tauri/resources/bundle/payload/codex/codex-package.tar.gz")));
  assert.ok(existsSync(join(root, "src-tauri/resources/bundle/payload/grok/grok.exe")));

  // 恢复当前宿主平台的 stub 清单，避免影响后续 cargo test
  const restore = spawnSync(process.execPath, [join(root, "scripts/prepare-bundle.mjs"), "--stub"], {
    encoding: "utf8",
  });
  assert.equal(restore.status, 0, restore.stderr);
});

test("prepare-bundle.mjs --mode thin --stub 生成瘦安装器清单并导出预压缩组件", async () => {
  const exportDir = await mkdtemp(join(tmpdir(), "tm-thin-export-"));
  try {
    const res = spawnSync(
      process.execPath,
      [
        join(root, "scripts/prepare-bundle.mjs"),
        "--stub",
        "--mode",
        "thin",
        "--target",
        "windows-x64",
        "--export-components",
        exportDir,
      ],
      { encoding: "utf8" }
    );
    assert.equal(res.status, 0, res.stderr);

    const manifestPath = join(root, "src-tauri/resources/bundle/bundle-manifest.json");
    const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
    assert.equal(manifest.mode, "thin");
    assert.equal(manifest.components.claude.compression, "gzip");
    assert.equal(manifest.components.grok.format, "binary");
    assert.equal(manifest.components.grok.compression, "gzip");
    assert.equal(manifest.components.grok.relativePath, "");
    assert.equal(manifest.components.codex.compression, "none");
    assert.equal(manifest.components.codex.format, "codex_package");
    assert.equal(manifest.components.orca.compression, "none");
    assert.equal(manifest.components.claude.relativePath, "");
    assert.ok(!existsSync(join(root, "src-tauri/resources/bundle/payload")));

    const targetMeta = JSON.parse(
      await readFile(join(exportDir, "windows-x64", "target-components.json"), "utf8")
    );
    assert.equal(targetMeta.target, "windows-x64");
    assert.ok(targetMeta.components.claude.assetName.endsWith(".gz"));
    assert.ok(existsSync(join(exportDir, "windows-x64", targetMeta.components.claude.assetName)));
    assert.ok(targetMeta.components.grok.assetName.endsWith(".gz"));
    assert.ok(existsSync(join(exportDir, "windows-x64", targetMeta.components.grok.assetName)));
    assert.ok(targetMeta.components.codex.assetName.endsWith("codex-package.tar.gz"));
    assert.equal(manifest.components.codex.companions, undefined);
    assert.ok(existsSync(join(exportDir, "windows-x64", targetMeta.components.codex.assetName)));
  } finally {
    await rm(exportDir, { recursive: true, force: true });
    // 恢复当前宿主平台的默认 stub 清单，避免影响后续 cargo test
    const restore = spawnSync(process.execPath, [join(root, "scripts/prepare-bundle.mjs"), "--stub"], {
      encoding: "utf8",
    });
    assert.equal(restore.status, 0, restore.stderr);
  }
});
