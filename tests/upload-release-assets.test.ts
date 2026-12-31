import assert from "node:assert/strict";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  buildGhUploadArgs,
  collectUploadFiles,
  parseArgs,
  uploadReleaseAssets,
} from "../scripts/upload-release-assets.mjs";

const repoRoot = fileURLToPath(new URL("../", import.meta.url));

test("upload-release-assets.mjs parseArgs 校验必需参数、默认值与正整数约束", () => {
  const parsed = parseArgs(["--tag", "v0.6.3", "--dir", "release-dist", "--repo", "org/repo"]);
  assert.deepEqual(parsed, {
    tag: "v0.6.3",
    dir: "release-dist",
    repo: "org/repo",
    concurrency: 6,
    maxRetries: 4,
  });

  const custom = parseArgs([
    "--tag",
    "v0.6.4",
    "--dir",
    "dist",
    "--concurrency",
    "3",
    "--max-retries",
    "5",
  ]);
  assert.equal(custom.concurrency, 3);
  assert.equal(custom.maxRetries, 5);

  assert.throws(() => parseArgs(["--dir", "dist"]), /用法/);
  assert.throws(() => parseArgs(["--tag", "v0.6.4"]), /用法/);
  assert.throws(() => parseArgs(["--tag", "v0.6.4", "--dir", "dist", "--concurrency", "0"]), /正整数/);
  assert.throws(() => parseArgs(["--tag", "v0.6.4", "--dir", "dist", "--max-retries", "-1"]), /正整数/);
  assert.throws(() => parseArgs(["--tag", "v0.6.4", "--dir", "dist", "--unknown"]), /无法识别的参数/);

  assert.deepEqual(
    buildGhUploadArgs({ tag: "v0.6.4", filePath: "/tmp/a.bin", repo: "org/repo" }),
    ["release", "upload", "v0.6.4", "/tmp/a.bin", "--repo", "org/repo", "--clobber"],
  );
  assert.deepEqual(
    buildGhUploadArgs({ tag: "v0.6.4", filePath: "/tmp/a.bin" }),
    ["release", "upload", "v0.6.4", "/tmp/a.bin", "--clobber"],
  );
});

test("upload-release-assets.mjs 排除隐藏文件与目录、按大文件优先调度并严格限制最大并发", async () => {
  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "tm-upload-order-"));
  try {
    await fs.writeFile(path.join(tmpDir, ".DS_Store"), Buffer.alloc(99999));
    await fs.mkdir(path.join(tmpDir, "nested-dir"));
    await fs.writeFile(path.join(tmpDir, "nested-dir", "ignored.bin"), Buffer.alloc(88888));

    const fixtures = [
      { name: "small.txt", size: 16 },
      { name: "huge.dmg", size: 8192 },
      { name: "medium.gz", size: 1024 },
      { name: "large.exe", size: 4096 },
      { name: "tiny.json", size: 8 },
      { name: "mid2.deb", size: 2048 },
    ];
    for (const f of fixtures) {
      await fs.writeFile(path.join(tmpDir, f.name), Buffer.alloc(f.size, 0x41));
    }

    const collected = await collectUploadFiles(tmpDir);
    assert.deepEqual(
      collected.map((f) => f.name),
      ["huge.dmg", "large.exe", "mid2.deb", "medium.gz", "small.txt", "tiny.json"],
      "应排除隐藏文件与目录，并按体积降序排列",
    );

    const dispatchOrder: string[] = [];
    let inFlight = 0;
    let maxInFlight = 0;

    const result = await uploadReleaseAssets({
      tag: "v0.6.4",
      dir: tmpDir,
      repo: "jasonmao-msj/matrix-setup",
      concurrency: 2,
      maxRetries: 3,
      log: () => {},
      warn: () => {},
      sleep: async () => {},
      executor: async (cmd, args, meta) => {
        assert.equal(cmd, "gh");
        assert.equal(args[0], "release");
        assert.equal(args[1], "upload");
        assert.equal(args[2], "v0.6.4");
        assert.ok(args.includes("--clobber"));
        assert.ok(args.includes("--repo"));
        dispatchOrder.push(meta.file.name);
        inFlight += 1;
        maxInFlight = Math.max(maxInFlight, inFlight);
        await new Promise((r) => setTimeout(r, 15));
        inFlight -= 1;
      },
    });

    assert.equal(result.total, 6);
    assert.equal(result.succeeded.length, 6);
    assert.equal(result.failed.length, 0);
    assert.equal(maxInFlight, 2, "最大并发数应受控且等于 concurrency=2");
    assert.deepEqual(
      dispatchOrder.slice(0, 2),
      ["huge.dmg", "large.exe"],
      "首批并发槽位必须优先派发体积最大的文件",
    );
  } finally {
    await fs.rm(tmpDir, { recursive: true, force: true });
  }
});

test("upload-release-assets.mjs 单文件瞬时失败按 2s/4s/8s 指数退避局部重试且不影响其他文件", async () => {
  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "tm-upload-retry-"));
  try {
    await fs.writeFile(path.join(tmpDir, "flaky.bin"), Buffer.alloc(4096, 0x11));
    await fs.writeFile(path.join(tmpDir, "healthy-a.bin"), Buffer.alloc(2048, 0x22));
    await fs.writeFile(path.join(tmpDir, "healthy-b.bin"), Buffer.alloc(1024, 0x33));

    const attemptMap = new Map<string, number>();
    const sleepDelays: number[] = [];

    const result = await uploadReleaseAssets({
      tag: "v0.6.4",
      dir: tmpDir,
      repo: "jasonmao-msj/matrix-setup",
      concurrency: 3,
      maxRetries: 4,
      baseDelayMs: 2000,
      log: () => {},
      warn: () => {},
      sleep: async (ms) => {
        sleepDelays.push(ms);
      },
      executor: async (_cmd, _args, meta) => {
        const count = (attemptMap.get(meta.file.name) ?? 0) + 1;
        attemptMap.set(meta.file.name, count);
        if (meta.file.name === "flaky.bin" && count <= 3) {
          throw new Error(`HTTP 502 transient error #${count}`);
        }
      },
    });

    assert.equal(result.succeeded.length, 3);
    assert.equal(attemptMap.get("flaky.bin"), 4, "瞬时失败文件应重试至第 4 次成功");
    assert.equal(attemptMap.get("healthy-a.bin"), 1, "正常文件不应受其他文件重试影响");
    assert.equal(attemptMap.get("healthy-b.bin"), 1, "正常文件不应受其他文件重试影响");
    assert.deepEqual(sleepDelays, [2000, 4000, 8000], "单文件重试退避间隔必须为 2s / 4s / 8s");
  } finally {
    await fs.rm(tmpDir, { recursive: true, force: true });
  }
});

test("upload-release-assets.mjs 超过重试上限后完成其余上传并抛出包含失败文件名的明确错误", async () => {
  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "tm-upload-fail-"));
  try {
    await fs.writeFile(path.join(tmpDir, "broken-asset.dmg"), Buffer.alloc(4096, 0xaa));
    await fs.writeFile(path.join(tmpDir, "ok-asset.exe"), Buffer.alloc(2048, 0xbb));

    let okCompleted = false;
    const sleepDelays: number[] = [];

    await assert.rejects(
      () =>
        uploadReleaseAssets({
          tag: "v0.6.4",
          dir: tmpDir,
          repo: "jasonmao-msj/matrix-setup",
          concurrency: 2,
          maxRetries: 3,
          baseDelayMs: 2000,
          log: () => {},
          warn: () => {},
          sleep: async (ms) => {
            sleepDelays.push(ms);
          },
          executor: async (_cmd, _args, meta) => {
            if (meta.file.name === "broken-asset.dmg") {
              throw new Error("HTTP 500 permanent failure");
            }
            okCompleted = true;
          },
        }),
      (err: Error & { failedFiles?: Array<{ name: string; attempts: number }> }) => {
        assert.match(err.message, /broken-asset\.dmg/, "报错信息必须列出失败文件名");
        assert.ok(Array.isArray(err.failedFiles) && err.failedFiles.length === 1);
        assert.equal(err.failedFiles[0].name, "broken-asset.dmg");
        assert.equal(err.failedFiles[0].attempts, 3);
        return true;
      },
    );

    assert.equal(okCompleted, true, "单文件失败不应中断其他正常文件上传");
    assert.deepEqual(sleepDelays, [2000, 4000]);
  } finally {
    await fs.rm(tmpDir, { recursive: true, force: true });
  }
});

test("offline-bundle.yml 与 cloud-e2e.yml 保持合并 macOS 双架构、并发上传与增量点将契约", async () => {
  const offlineYml = await fs.readFile(
    path.join(repoRoot, ".github", "workflows", "offline-bundle.yml"),
    "utf8",
  );
  assert.match(offlineYml, /"extra_bundle_target":"macos-x64"/);
  assert.match(offlineYml, /"extra_rust_target":"x86_64-apple-darwin"/);
  assert.doesNotMatch(
    offlineYml,
    /"bundle_target":"macos-x64"/,
    "macos-x64 应合并至 macos-arm64 同机伴随交叉构建，不再单独拉第二台 macos-15",
  );
  assert.match(offlineYml, /name:\s*thin-components-\$\{\{\s*matrix\.extra_bundle_target\s*\}\}/);
  assert.match(
    offlineYml,
    /name:\s*\$\{\{\s*needs\.plan_matrix\.outputs\.bundle_mode\s*\}\}-installer-\$\{\{\s*matrix\.extra_bundle_target\s*\}\}/,
  );
  assert.match(
    offlineYml,
    /node scripts\/upload-release-assets\.mjs --tag "\$tag" --dir release-dist --repo "\$GH_REPO" --concurrency 6/,
  );

  const cloudYml = await fs.readFile(
    path.join(repoRoot, ".github", "workflows", "cloud-e2e.yml"),
    "utf8",
  );
  assert.match(cloudYml, /since_ref:/);
  assert.match(cloudYml, /fetch-depth:\s*\$\{\{\s*inputs\.since_ref != '' && 0 \|\| 1\s*\}\}/);
  assert.match(cloudYml, /cmd\+=\(--since "\$SINCE_REF_INPUT"\)/);
});
