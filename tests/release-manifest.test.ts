import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { buildReleaseArtifacts } from "../scripts/generate-release-manifest.mjs";

test("generate-release-manifest.mjs 将带空格的各平台安装包规范化并输出标准 release-manifest.json", async () => {
  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-release-manifest-"));
  try {
    const inputDir = path.join(tmpRoot, "raw");
    const outputDir = path.join(tmpRoot, "dist");

    const winDir = path.join(inputDir, "offline-installer-windows-x64");
    const macDir = path.join(inputDir, "offline-installer-macos-arm64");
    await fs.mkdir(winDir, { recursive: true });
    await fs.mkdir(macDir, { recursive: true });

    const winPayload = Buffer.from("windows-nsis-offline-installer-payload");
    const macPayload = Buffer.from("macos-dmg-offline-installer-payload");
    await fs.writeFile(path.join(winDir, "Token Matrix_0.1.0_x64-setup.exe"), winPayload);
    await fs.writeFile(path.join(macDir, "Token Matrix_0.1.0_aarch64.dmg"), macPayload);

    const { manifest } = await buildReleaseArtifacts({
      inputDir,
      outputDir,
      repo: "jasonmao-msj/matrix-setup",
      tag: "v0.1.0",
    });

    assert.equal(manifest.schemaVersion, 1);
    assert.equal(manifest.tag, "v0.1.0");
    assert.equal(manifest.version, "0.1.0");
    assert.equal(manifest.prerelease, false);
    assert.equal(manifest.deepLink.scheme, "tokenmatrix");
    assert.equal(manifest.deepLink.connectTemplate, "tokenmatrix://connect?key={key}");
    assert.ok(manifest.bundledComponents.ccswitch);
    assert.ok(manifest.bundledComponents.codex);

    const winPkg = manifest.packages["windows-x64"];
    assert.ok(winPkg);
    assert.equal(winPkg.fileName, "token-matrix-setup-0.1.0-windows-x64.exe");
    assert.equal(winPkg.size, winPayload.length);
    assert.equal(winPkg.sha256, createHash("sha256").update(winPayload).digest("hex"));
    assert.equal(
      winPkg.downloadUrl,
      "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.1.0/token-matrix-setup-0.1.0-windows-x64.exe",
    );

    const macPkg = manifest.packages["macos-arm64"];
    assert.ok(macPkg);
    assert.equal(macPkg.fileName, "token-matrix-setup-0.1.0-macos-arm64.dmg");

    const sums = await fs.readFile(path.join(outputDir, "SHA256SUMS.txt"), "utf8");
    assert.ok(sums.includes(`${winPkg.sha256}  ${winPkg.fileName}`));
    assert.ok(sums.includes(`${macPkg.sha256}  ${macPkg.fileName}`));
  } finally {
    await fs.rm(tmpRoot, { recursive: true, force: true });
  }
});

test("generate-release-manifest.mjs 自动识别 rc/beta 预发布版本标签", async () => {
  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-release-rc-"));
  try {
    const inputDir = path.join(tmpRoot, "raw");
    const outputDir = path.join(tmpRoot, "dist");
    const winDir = path.join(inputDir, "offline-installer-windows-x64");
    await fs.mkdir(winDir, { recursive: true });
    await fs.writeFile(path.join(winDir, "Token Matrix_0.2.0-rc.1_x64-setup.exe"), "rc-payload");

    const { manifest } = await buildReleaseArtifacts({
      inputDir,
      outputDir,
      repo: "jasonmao-msj/matrix-setup",
      tag: "v0.2.0-rc.1",
    });

    assert.equal(manifest.prerelease, true);
    assert.equal(
      manifest.packages["windows-x64"].fileName,
      "token-matrix-setup-0.2.0-rc.1-windows-x64.exe",
    );
  } finally {
    await fs.rm(tmpRoot, { recursive: true, force: true });
  }
});

test("generate-release-manifest.mjs 支持 thin 模式合并预压缩组件生成 components-manifest.json", async () => {
  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-release-thin-"));
  try {
    const inputDir = path.join(tmpRoot, "raw");
    const compDir = path.join(tmpRoot, "components");
    const outputDir = path.join(tmpRoot, "dist");

    const winDir = path.join(inputDir, "thin-installer-windows-x64");
    const winCompDir = path.join(compDir, "thin-components-windows-x64", "windows-x64");
    await fs.mkdir(winDir, { recursive: true });
    await fs.mkdir(winCompDir, { recursive: true });

    await fs.writeFile(path.join(winDir, "Token Matrix_0.2.0_x64-setup.exe"), Buffer.from("thin-exe"));
    const gzBytes = Buffer.from("gzipped-claude-payload");
    const gzSha = createHash("sha256").update(gzBytes).digest("hex");
    await fs.writeFile(
      path.join(winCompDir, "component-claude-2.1.334-windows-x64-claude.exe.gz"),
      gzBytes,
    );
    await fs.writeFile(
      path.join(winCompDir, "target-components.json"),
      JSON.stringify({
        target: "windows-x64",
        components: {
          claude: {
            id: "claude",
            title: "Claude Code",
            kind: "cli",
            version: "2.1.334",
            minimumVersion: "2.1.334",
            format: "binary",
            filename: "claude.exe",
            assetName: "component-claude-2.1.334-windows-x64-claude.exe.gz",
            sha256: "a".repeat(64),
            size: 1024,
            compression: "gzip",
            compressedSha256: gzSha,
            compressedSize: gzBytes.length,
            upstreamUrl: "https://example.com/claude.exe",
          },
        },
      }),
    );

    const { manifest, componentsManifest } = await buildReleaseArtifacts({
      inputDir,
      outputDir,
      componentsDir: compDir,
      bundleMode: "thin",
      repo: "jasonmao-msj/matrix-setup",
      tag: "v0.2.0",
    });

    assert.equal(manifest.bundleMode, "thin");
    assert.equal(manifest.componentsManifest, "components-manifest.json");
    assert.ok(componentsManifest?.targets["windows-x64"]?.claude);

    const sums = await fs.readFile(path.join(outputDir, "SHA256SUMS.txt"), "utf8");
    assert.ok(sums.includes(`${gzSha}  component-claude-2.1.334-windows-x64-claude.exe.gz`));
  } finally {
    await fs.rm(tmpRoot, { recursive: true, force: true });
  }
});
