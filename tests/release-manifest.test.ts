import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import http from "node:http";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { buildReleaseArtifacts } from "../scripts/generate-release-manifest.mjs";
import {
  normalizeVersionArg,
  replaceCargoTomlPackageVersion,
  syncProjectVersion,
} from "../scripts/sync-version.mjs";
import {
  applyDirectCosProxyEnv,
  installerObjectKey,
  isTencentCosEndpoint,
  putFile,
} from "../scripts/sync-release-to-cos.mjs";

test("generate-release-manifest.mjs 将带空格的各平台安装包规范化并输出标准 release-manifest.json", async () => {
  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-release-manifest-"));
  try {
    const inputDir = path.join(tmpRoot, "raw");
    const outputDir = path.join(tmpRoot, "dist");

    const winDir = path.join(inputDir, "offline-installer-windows-x64");
    const macDir = path.join(inputDir, "offline-installer-macos-arm64");
    const linuxDir = path.join(inputDir, "offline-installer-linux-x64");
    await fs.mkdir(winDir, { recursive: true });
    await fs.mkdir(macDir, { recursive: true });
    await fs.mkdir(linuxDir, { recursive: true });

    const winPayload = Buffer.from("windows-nsis-offline-installer-payload");
    const macPayload = Buffer.from("macos-dmg-offline-installer-payload");
    const linuxPayload = Buffer.from("linux-deb-offline-installer-payload");
    await fs.writeFile(path.join(winDir, "Token Matrix_0.1.0_x64-setup.exe"), winPayload);
    await fs.writeFile(path.join(macDir, "Token Matrix_0.1.0_aarch64.dmg"), macPayload);
    await fs.writeFile(path.join(linuxDir, "Token Matrix_0.1.0_amd64.deb"), linuxPayload);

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

    const linuxPkg = manifest.packages["linux-x64"];
    assert.ok(linuxPkg);
    assert.equal(linuxPkg.os, "linux");
    assert.equal(linuxPkg.arch, "x64");
    assert.equal(linuxPkg.format, "deb");
    assert.equal(linuxPkg.fileName, "token-matrix-setup-0.1.0-linux-x64.deb");

    const sums = await fs.readFile(path.join(outputDir, "SHA256SUMS.txt"), "utf8");
    assert.ok(sums.includes(`${winPkg.sha256}  ${winPkg.fileName}`));
    assert.ok(sums.includes(`${macPkg.sha256}  ${macPkg.fileName}`));
    assert.ok(sums.includes(`${linuxPkg.sha256}  ${linuxPkg.fileName}`));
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

test("sync-release-to-cos.mjs 支持 UserNetworkTooSlow 自动重试及大文件分片并发上传", async () => {
  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-cos-mpu-"));
  const uploadedParts = new Map<number, Buffer>();
  let singleAttempts = 0;
  let completedXml = "";

  const server = http.createServer(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk as Buffer);
    const body = Buffer.concat(chunks);
    const url = new URL(req.url || "/", "http://127.0.0.1");

    if (req.method === "PUT" && url.pathname.endsWith("/small.bin") && !url.searchParams.has("partNumber")) {
      singleAttempts += 1;
      if (singleAttempts === 1) {
        res.writeHead(400, { "content-type": "application/xml" });
        res.end("<Error><Code>UserNetworkTooSlow</Code></Error>");
        return;
      }
      res.writeHead(200);
      res.end();
      return;
    }

    if (req.method === "POST" && url.searchParams.has("uploads")) {
      res.writeHead(200, { "content-type": "application/xml" });
      res.end("<InitiateMultipartUploadResult><UploadId>mpu-test-1</UploadId></InitiateMultipartUploadResult>");
      return;
    }

    if (req.method === "PUT" && url.searchParams.get("uploadId") === "mpu-test-1") {
      const partNo = Number(url.searchParams.get("partNumber"));
      uploadedParts.set(partNo, body);
      res.writeHead(200, { etag: `"etag-${partNo}"` });
      res.end();
      return;
    }

    if (req.method === "POST" && url.searchParams.get("uploadId") === "mpu-test-1") {
      completedXml = body.toString("utf8");
      res.writeHead(200, { "content-type": "application/xml" });
      res.end("<CompleteMultipartUploadResult><Key>large.bin</Key></CompleteMultipartUploadResult>");
      return;
    }

    res.writeHead(404);
    res.end();
  });

  const { promise: listenReady, resolve: onListen } = Promise.withResolvers<void>();
  server.listen(0, "127.0.0.1", () => onListen());
  await listenReady;
  const addr = server.address();
  const port = typeof addr === "object" && addr ? addr.port : 0;

  try {
    const cfg = {
      bucket: "test-bucket",
      region: "ap-shanghai",
      endpoint: `http://127.0.0.1:${port}`,
      secretId: "ak-test",
      secretKey: "sk-test",
      forcePathStyle: true,
    };

    const smallFile = path.join(tmpRoot, "small.bin");
    const smallBuf = Buffer.from("retryable-cos-payload");
    await fs.writeFile(smallFile, smallBuf);
    await putFile(
      cfg,
      "installers/small.bin",
      smallFile,
      smallBuf.length,
      createHash("sha256").update(smallBuf).digest("hex"),
      "application/octet-stream",
      { multipartThreshold: 1024 },
    );
    assert.equal(singleAttempts, 2, "遇到 UserNetworkTooSlow 后应自动重试并成功");

    const largeFile = path.join(tmpRoot, "large.bin");
    const largeBuf = Buffer.alloc(2500, 0x5a);
    await fs.writeFile(largeFile, largeBuf);
    await putFile(
      cfg,
      "installers/large.bin",
      largeFile,
      largeBuf.length,
      createHash("sha256").update(largeBuf).digest("hex"),
      "application/octet-stream",
      { multipartThreshold: 1024, partSize: 1000, partConcurrency: 2 },
    );
    assert.equal(uploadedParts.size, 3);
    assert.equal(
      Buffer.concat([uploadedParts.get(1)!, uploadedParts.get(2)!, uploadedParts.get(3)!]).length,
      2500,
    );
    assert.ok(completedXml.includes("<PartNumber>1</PartNumber><ETag>\"etag-1\"</ETag>"));
    assert.ok(completedXml.includes("<PartNumber>3</PartNumber><ETag>\"etag-3\"</ETag>"));
  } finally {
    server.close();
    await fs.rm(tmpRoot, { recursive: true, force: true });
  }
});

test("sync-release-to-cos.mjs 直连腾讯云 COS 时剥离本地代理变量并允许显式覆写", () => {
  const cosEnv: Record<string, string> = {
    HTTP_PROXY: "http://127.0.0.1:7897",
    https_proxy: "http://127.0.0.1:7897",
    ALL_PROXY: "http://127.0.0.1:7897",
    NO_PROXY: "localhost,127.0.0.1",
  };
  const res1 = applyDirectCosProxyEnv("https://cos.ap-shanghai.myqcloud.com", cosEnv);
  assert.equal(res1.bypassed, true);
  assert.deepEqual(res1.removedKeys, ["HTTP_PROXY", "ALL_PROXY", "https_proxy"]);
  assert.equal(cosEnv.HTTP_PROXY, undefined);
  assert.equal(cosEnv.https_proxy, undefined);
  assert.equal(cosEnv.ALL_PROXY, undefined);
  assert.equal(cosEnv.NO_PROXY, "localhost,127.0.0.1,.myqcloud.com");
  assert.equal(cosEnv.no_proxy, ".myqcloud.com");

  // 重复调用不会重复追加 .myqcloud.com
  applyDirectCosProxyEnv("https://cos.ap-shanghai.myqcloud.com", cosEnv);
  assert.equal(cosEnv.NO_PROXY, "localhost,127.0.0.1,.myqcloud.com");

  // 显式允许代理时保持原样
  const allowEnv: Record<string, string> = {
    HTTPS_PROXY: "http://127.0.0.1:7897",
    COS_ALLOW_PROXY: "true",
  };
  const res2 = applyDirectCosProxyEnv("https://cos.ap-shanghai.myqcloud.com", allowEnv);
  assert.equal(res2.bypassed, false);
  assert.equal(allowEnv.HTTPS_PROXY, "http://127.0.0.1:7897");

  // 非腾讯云 COS 端点不剥离代理
  const awsEnv: Record<string, string> = {
    HTTPS_PROXY: "http://127.0.0.1:7897",
  };
  const res3 = applyDirectCosProxyEnv("https://s3.us-west-2.amazonaws.com", awsEnv);
  assert.equal(res3.bypassed, false);
  assert.equal(awsEnv.HTTPS_PROXY, "http://127.0.0.1:7897");
});

test("sync-release-to-cos.mjs 生成与官网 client-release 对齐的规范安装包对象键", () => {
  assert.equal(
    installerObjectKey("installers/", "matrix-setup", "0.2.0", {
      os: "windows",
      arch: "x64",
      fileName: "token-matrix-setup-0.2.0-windows-x64.exe",
    }),
    "installers/matrix-setup/0.2.0/matrix-setup-0.2.0-windows-x64.exe",
  );
  assert.equal(
    installerObjectKey("installers/", "matrix-setup", "0.2.0", {
      os: "macos",
      arch: "arm64",
      fileName: "token-matrix-setup-0.2.0-macos-arm64.dmg",
    }),
    "installers/matrix-setup/0.2.0/matrix-setup-0.2.0-macos-arm64.dmg",
  );
  assert.equal(
    installerObjectKey("installers/", "matrix-setup", "0.2.0", {
      os: "linux",
      arch: "x64",
      fileName: "token-matrix-setup-0.2.0-linux-x64.deb",
    }),
    "installers/matrix-setup/0.2.0/matrix-setup-0.2.0-linux-x64.deb",
  );
  // 缺少 os/arch 时安全回退到原始 fileName
  assert.equal(
    installerObjectKey("installers/", "matrix-setup", "0.2.0", {
      fileName: "custom-installer.bin",
    }),
    "installers/matrix-setup/0.2.0/custom-installer.bin",
  );
});

test("sync-release-to-cos.mjs 在 uploadEndpoint 返回 BucketAccelerateNotEnabled 时自动回退主端点", async () => {
  assert.equal(isTencentCosEndpoint("https://cos.accelerate.myqcloud.com"), true);
  assert.equal(isTencentCosEndpoint("https://cos.ap-shanghai.myqcloud.com"), true);
  assert.equal(isTencentCosEndpoint("https://s3.us-west-2.amazonaws.com"), false);

  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-cos-fallback-"));
  let accelHits = 0;
  let primaryHits = 0;

  const accelServer = http.createServer((_req, res) => {
    accelHits += 1;
    res.writeHead(400, { "content-type": "application/xml" });
    res.end("<Error><Code>BucketAccelerateNotEnabled</Code></Error>");
  });
  const primaryServer = http.createServer(async (req, res) => {
    for await (const _chunk of req) {
      // drain
    }
    primaryHits += 1;
    res.writeHead(200);
    res.end();
  });

  const l1 = Promise.withResolvers<void>();
  const l2 = Promise.withResolvers<void>();
  accelServer.listen(0, "127.0.0.1", () => l1.resolve());
  primaryServer.listen(0, "127.0.0.1", () => l2.resolve());
  await Promise.all([l1.promise, l2.promise]);

  const p1 = (accelServer.address() as { port: number }).port;
  const p2 = (primaryServer.address() as { port: number }).port;

  try {
    const file = path.join(tmpRoot, "pkg.bin");
    const buf = Buffer.from("cos-accelerate-fallback");
    await fs.writeFile(file, buf);

    await putFile(
      {
        bucket: "test-bucket",
        region: "ap-shanghai",
        endpoint: `http://127.0.0.1:${p2}`,
        uploadEndpoint: `http://127.0.0.1:${p1}`,
        secretId: "ak-test",
        secretKey: "sk-test",
        forcePathStyle: true,
      },
      "installers/pkg.bin",
      file,
      buf.length,
      createHash("sha256").update(buf).digest("hex"),
      "application/octet-stream",
      { multipartThreshold: 1024, retryBaseDelayMs: 0 },
    );
    assert.equal(accelHits, 1, "应先尝试上传加速端点");
    assert.equal(primaryHits, 1, "BucketAccelerateNotEnabled 时应立即回退主端点完成上传");
  } finally {
    accelServer.close();
    primaryServer.close();
    await fs.rm(tmpRoot, { recursive: true, force: true });
  }
});

test("sync-version.mjs 原子同步六处锁步版本号并拒绝非法版本", async () => {
  assert.equal(normalizeVersionArg("v0.5.7"), "0.5.7");
  assert.throws(() => normalizeVersionArg("not-a-semver"));

  const sampleToml = `[package]\nname = "matrix-setup"\nversion = "0.5.6"\n\n[dependencies]\nserde = { version = "1" }\n`;
  const sampleTmMediaToml = `[package]\nname = "tm-media"\nversion = "0.5.6"\n\n[dependencies]\nserde = { version = "1" }\n`;
  const replaced = replaceCargoTomlPackageVersion(sampleToml, "0.5.7");
  assert.match(replaced, /\[package\]\nname = "matrix-setup"\nversion = "0\.5\.7"/);
  assert.match(replaced, /serde = \{ version = "1" \}/, "不应改动依赖段版本号");

  const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), "tm-sync-ver-"));
  try {
    await fs.mkdir(path.join(tmpRoot, "src-tauri", "crates", "tm-media"), { recursive: true });
    await fs.writeFile(path.join(tmpRoot, "package.json"), JSON.stringify({ name: "matrix-setup", version: "0.5.6" }));
    await fs.writeFile(
      path.join(tmpRoot, "package-lock.json"),
      JSON.stringify({ name: "matrix-setup", version: "0.5.6", packages: { "": { name: "matrix-setup", version: "0.5.6" } } }),
    );
    await fs.writeFile(
      path.join(tmpRoot, "src-tauri", "tauri.conf.json"),
      JSON.stringify({ productName: "Token Matrix", version: "0.5.6" }),
    );
    await fs.writeFile(path.join(tmpRoot, "src-tauri", "Cargo.toml"), sampleToml);
    await fs.writeFile(
      path.join(tmpRoot, "src-tauri", "crates", "tm-media", "Cargo.toml"),
      sampleTmMediaToml,
    );

    const { version } = await syncProjectVersion("v0.6.0", {
      repoRoot: tmpRoot,
      refreshCargoLock: false,
    });
    assert.equal(version, "0.6.0");
    assert.equal(JSON.parse(await fs.readFile(path.join(tmpRoot, "package.json"), "utf8")).version, "0.6.0");
    const lock = JSON.parse(await fs.readFile(path.join(tmpRoot, "package-lock.json"), "utf8"));
    assert.equal(lock.version, "0.6.0");
    assert.equal(lock.packages[""].version, "0.6.0");
    assert.equal(
      JSON.parse(await fs.readFile(path.join(tmpRoot, "src-tauri", "tauri.conf.json"), "utf8")).version,
      "0.6.0",
    );
    assert.match(
      await fs.readFile(path.join(tmpRoot, "src-tauri", "Cargo.toml"), "utf8"),
      /version = "0\.6\.0"/,
    );
    assert.match(
      await fs.readFile(path.join(tmpRoot, "src-tauri", "crates", "tm-media", "Cargo.toml"), "utf8"),
      /version = "0\.6\.0"/,
    );
  } finally {
    await fs.rm(tmpRoot, { recursive: true, force: true });
  }
});

test("offline-bundle.yml 正式版原子转正后等待 GitHub /releases/latest 刷新再推送 Webhook", async () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  const yml = await fs.readFile(
    path.join(repoRoot, ".github", "workflows", "offline-bundle.yml"),
    "utf8",
  );
  const editIdx = yml.indexOf(
    'gh release edit "$RELEASE_TAG" --repo "$GH_REPO" --draft=false --prerelease=false',
  );
  const latestPollIdx = yml.indexOf('gh api "repos/${GH_REPO}/releases/latest"');
  const webhookIdx = yml.indexOf("主动推送 Release 清单至管理后台 Webhook");
  assert.ok(editIdx > 0, "缺少正式版原子转正步骤");
  assert.ok(latestPollIdx > editIdx, "原子转正后必须探测 GitHub /releases/latest 是否已刷新");
  assert.ok(webhookIdx > latestPollIdx, "探测 /releases/latest 必须位于推送 Webhook 之前");
});
