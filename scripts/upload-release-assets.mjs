#!/usr/bin/env node
/**
 * GitHub Release 产物并发上传器（零外部依赖）：
 * - 扫描指定目录内所有普通文件（排除隐藏文件与子目录）
 * - 按文件体积降序优先调度大文件，优化长尾并发利用率
 * - 单文件独立调用 `gh release upload <tag> <file> --clobber`，瞬时失败按 2s/4s/8s 指数退避局部重试
 */
import { spawn } from "node:child_process";
import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const DEFAULT_CONCURRENCY = 6;
const DEFAULT_MAX_RETRIES = 4;
const DEFAULT_BASE_DELAY_MS = 2000;

function parsePositiveInt(raw, flagName) {
  const num = Number(raw);
  if (!Number.isInteger(num) || num < 1) {
    throw new Error(`${flagName} 必须为正整数，实际收到: ${raw}`);
  }
  return num;
}

export function parseArgs(argv) {
  const opts = {
    tag: "",
    dir: "",
    repo: process.env.GH_REPO || process.env.GITHUB_REPOSITORY || "",
    concurrency: DEFAULT_CONCURRENCY,
    maxRetries: DEFAULT_MAX_RETRIES,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--tag") opts.tag = argv[++i] || "";
    else if (arg === "--dir") opts.dir = argv[++i] || "";
    else if (arg === "--repo") opts.repo = argv[++i] || "";
    else if (arg === "--concurrency") opts.concurrency = parsePositiveInt(argv[++i], "--concurrency");
    else if (arg === "--max-retries") opts.maxRetries = parsePositiveInt(argv[++i], "--max-retries");
    else {
      throw new Error(`无法识别的参数: ${arg}`);
    }
  }

  if (!opts.tag || !opts.dir) {
    throw new Error(
      "用法: node scripts/upload-release-assets.mjs --tag <tag> --dir <release-dist> [--repo <owner/name>] [--concurrency 6] [--max-retries 4]",
    );
  }

  return opts;
}

export function buildGhUploadArgs({ tag, filePath, repo = "" }) {
  const args = ["release", "upload", tag, filePath];
  if (repo) {
    args.push("--repo", repo);
  }
  args.push("--clobber");
  return args;
}

export async function collectUploadFiles(dir) {
  const entries = await fs.readdir(dir, { withFileTypes: true });
  const files = [];

  for (const entry of entries) {
    if (!entry.isFile() || entry.name.startsWith(".")) {
      continue;
    }
    const filePath = path.join(dir, entry.name);
    const info = await fs.stat(filePath);
    files.push({
      name: entry.name,
      filePath,
      size: info.size,
    });
  }

  // 按体积降序优先调度大文件，避免大文件落入尾部拉长整体墙钟耗时
  files.sort((a, b) => b.size - a.size || a.name.localeCompare(b.name));
  return files;
}

export function defaultGhExecutor(cmd, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout?.on("data", (chunk) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr?.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
    });
    child.on("error", (err) => {
      reject(new Error(`启动 ${cmd} 失败: ${err.message}`));
    });
    child.on("close", (code) => {
      if (code === 0) {
        resolve({ code: 0, stdout, stderr });
      } else {
        const detail = (stderr || stdout).trim().slice(-300);
        reject(new Error(`${cmd} 退出码 ${code}${detail ? `: ${detail}` : ""}`));
      }
    });
  });
}

const defaultSleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function formatMiB(bytes) {
  return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
}

export async function uploadReleaseAssets({
  tag,
  dir,
  repo = "",
  concurrency = DEFAULT_CONCURRENCY,
  maxRetries = DEFAULT_MAX_RETRIES,
  baseDelayMs = DEFAULT_BASE_DELAY_MS,
  executor = defaultGhExecutor,
  sleep = defaultSleep,
  log = console.log,
  warn = console.warn,
}) {
  if (!tag) throw new Error("缺少必需参数 --tag");
  if (!dir) throw new Error("缺少必需参数 --dir");
  const effectiveConcurrency = parsePositiveInt(concurrency, "concurrency");
  const effectiveMaxRetries = parsePositiveInt(maxRetries, "maxRetries");

  const files = await collectUploadFiles(dir);
  if (files.length === 0) {
    throw new Error(`未在 ${dir} 找到可上传的产物文件`);
  }

  const totalBytes = files.reduce((sum, f) => sum + f.size, 0);
  const startedAt = Date.now();
  log(
    `[upload] 开始并发上传 ${files.length} 个产物 (${formatMiB(totalBytes)}) 至 ${tag}${repo ? ` (${repo})` : ""}，并发=${Math.min(effectiveConcurrency, files.length)}，单文件最大尝试=${effectiveMaxRetries}`,
  );

  let cursor = 0;
  let completedCount = 0;
  const succeeded = [];
  const failed = [];

  async function worker() {
    while (cursor < files.length) {
      const idx = cursor;
      cursor += 1;
      const file = files[idx];
      const args = buildGhUploadArgs({ tag, filePath: file.filePath, repo });
      const fileStart = Date.now();
      let lastError = null;
      let uploaded = false;
      let usedAttempts = 0;

      for (let attempt = 1; attempt <= effectiveMaxRetries; attempt += 1) {
        usedAttempts = attempt;
        try {
          await executor("gh", args, { file, attempt, maxRetries: effectiveMaxRetries });
          uploaded = true;
          break;
        } catch (err) {
          lastError = err instanceof Error ? err.message : String(err);
          if (attempt < effectiveMaxRetries) {
            const delayMs = baseDelayMs * 2 ** (attempt - 1);
            warn(
              `::warning::[upload] ${file.name} 第 ${attempt}/${effectiveMaxRetries} 次上传失败 (${lastError})，${(delayMs / 1000).toFixed(1)}s 后重试...`,
            );
            await sleep(delayMs);
          }
        }
      }

      completedCount += 1;
      const fileElapsedMs = Date.now() - fileStart;
      if (uploaded) {
        succeeded.push({
          name: file.name,
          size: file.size,
          attempts: usedAttempts,
          elapsedMs: fileElapsedMs,
        });
        log(
          `[upload] (${completedCount}/${files.length}) OK ${file.name} (${formatMiB(file.size)}, ${(fileElapsedMs / 1000).toFixed(1)}s${usedAttempts > 1 ? `, retry=${usedAttempts - 1}` : ""})`,
        );
      } else {
        failed.push({
          name: file.name,
          size: file.size,
          attempts: usedAttempts,
          error: lastError || "未知错误",
        });
        warn(
          `::error::[upload] (${completedCount}/${files.length}) FAIL ${file.name}（已重试耗尽 ${usedAttempts} 次）: ${lastError}`,
        );
      }
    }
  }

  const workerCount = Math.min(effectiveConcurrency, files.length);
  await Promise.all(Array.from({ length: workerCount }, () => worker()));

  const elapsedMs = Date.now() - startedAt;
  log(
    `[upload] 上传结束：成功 ${succeeded.length}/${files.length}，失败 ${failed.length}，总计 ${formatMiB(totalBytes)}，总耗时 ${(elapsedMs / 1000).toFixed(1)}s`,
  );

  if (failed.length > 0) {
    const failedNames = failed.map((f) => `${f.name} (${f.error})`).join("; ");
    const err = new Error(
      `共 ${failed.length} 个 Release 产物上传失败（重试耗尽）: ${failedNames}`,
    );
    err.failedFiles = failed;
    throw err;
  }

  return {
    total: files.length,
    succeeded,
    failed,
    totalBytes,
    elapsedMs,
  };
}

const isMain =
  typeof process.argv[1] === "string" &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;

if (isMain) {
  try {
    const opts = parseArgs(process.argv.slice(2));
    await uploadReleaseAssets(opts);
  } catch (err) {
    console.error(`[upload] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }
}
