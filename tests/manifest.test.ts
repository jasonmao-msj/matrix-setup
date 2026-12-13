import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));

test("bundle-catalog.json 覆盖全部 6 个目标平台与 5 大核心原生组件且归档成员配置有效", async () => {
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

  // 防回归：Windows Codex CLI 随包提取 Code Mode 宿主与沙箱辅助运行时
  for (const winTarget of ["windows-x64", "windows-arm64"]) {
    assert.deepEqual(catalog.components.codex.targets[winTarget].extraMembers, [
      "codex-code-mode-host.exe",
      "codex-command-runner.exe",
      "codex-windows-sandbox-setup.exe",
    ]);
  }

  // 防回归：macOS / Linux Codex CLI 随包配置独立 codex-code-mode-host 归档
  for (const unixTarget of ["macos-arm64", "macos-x64", "linux-x64", "linux-arm64"]) {
    const extras = catalog.components.codex.targets[unixTarget].extraArchives;
    assert.ok(Array.isArray(extras) && extras.length === 1, `${unixTarget} 缺少 extraArchives`);
    assert.equal(extras[0].id, "codex-code-mode-host");
    assert.equal(extras[0].filename, "codex-code-mode-host");
    assert.match(extras[0].sha256, /^[0-9a-f]{64}$/);
    assert.match(extras[0].url, /^https:\/\/.*codex-code-mode-host-/);
    assert.notEqual(
      extras[0].url,
      catalog.components.codex.targets[unixTarget].url,
      `${unixTarget} extraArchive URL 不能复用主包地址`
    );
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
  assert.equal(manifest.components.codex.format, "binary");
  assert.deepEqual(
    manifest.components.codex.companions.map((c: { id: string }) => c.id),
    ["codex-code-mode-host", "codex-command-runner", "codex-windows-sandbox-setup"]
  );
  assert.ok(existsSync(join(root, "src-tauri/resources/bundle/payload/codex/codex-code-mode-host.exe")));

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
    assert.equal(manifest.components.orca.compression, "none");
    assert.equal(manifest.components.claude.relativePath, "");
    assert.ok(!existsSync(join(root, "src-tauri/resources/bundle/payload")));

    const targetMeta = JSON.parse(
      await readFile(join(exportDir, "windows-x64", "target-components.json"), "utf8")
    );
    assert.equal(targetMeta.target, "windows-x64");
    assert.ok(targetMeta.components.claude.assetName.endsWith(".gz"));
    assert.ok(existsSync(join(exportDir, "windows-x64", targetMeta.components.claude.assetName)));

    // 防回归：thin 模式下 Codex 伴随运行库同步预压缩导出并写入 manifest.companions
    assert.deepEqual(
      manifest.components.codex.companions.map((c: { id: string }) => c.id),
      ["codex-code-mode-host", "codex-command-runner", "codex-windows-sandbox-setup"]
    );
    for (const compId of ["codex-code-mode-host", "codex-command-runner", "codex-windows-sandbox-setup"]) {
      assert.ok(targetMeta.components[compId], `thin 导出缺少 ${compId}`);
      assert.ok(targetMeta.components[compId].assetName.endsWith(".gz"));
      assert.ok(existsSync(join(exportDir, "windows-x64", targetMeta.components[compId].assetName)));
    }
  } finally {
    await rm(exportDir, { recursive: true, force: true });
    // 恢复当前宿主平台的默认 stub 清单，避免影响后续 cargo test
    const restore = spawnSync(process.execPath, [join(root, "scripts/prepare-bundle.mjs"), "--stub"], {
      encoding: "utf8",
    });
    assert.equal(restore.status, 0, restore.stderr);
  }
});
