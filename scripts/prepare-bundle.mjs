import { createHash } from "node:crypto";
import { spawn } from "node:child_process";
import { createReadStream, createWriteStream } from "node:fs";
import {
  chmod,
  copyFile,
  mkdir,
  mkdtemp,
  readFile,
  rename,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { basename, join } from "node:path";
import { pipeline } from "node:stream/promises";
import { fileURLToPath } from "node:url";
import { createGzip } from "node:zlib";

const rootDir = fileURLToPath(new URL("../", import.meta.url));
const catalogPath = join(rootDir, "scripts/bundle-catalog.json");
const bundleDir = join(rootDir, "src-tauri/resources/bundle");
const payloadDir = join(bundleDir, "payload");
const cacheDir =
  process.env.MATRIX_BUNDLE_CACHE_DIR || join(rootDir, "src-tauri/target/bundle-cache");

function argValue(args, flag) {
  const idx = args.indexOf(flag);
  return idx !== -1 && args[idx + 1] ? args[idx + 1] : "";
}

function resolveTarget(args) {
  const explicit = argValue(args, "--target");
  if (explicit) return explicit;
  const rawPlatform = process.env.TAURI_ENV_PLATFORM || process.platform;
  const rawArch = process.env.TAURI_ENV_ARCH || process.arch;
  const os =
    { win32: "windows", darwin: "macos", macos: "macos", linux: "linux" }[rawPlatform] ||
    rawPlatform;
  const arch = { x86_64: "x64", aarch64: "arm64" }[rawArch] || rawArch;
  return `${os}-${arch}`;
}

function resolveMode(args) {
  const raw = (argValue(args, "--mode") || process.env.MATRIX_BUNDLE_MODE || "offline").toLowerCase();
  if (raw !== "offline" && raw !== "thin") {
    throw new Error(`不支持的打包模式 --mode ${raw}（可选：offline | thin）`);
  }
  return raw;
}

async function sha256File(path) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) {
    hash.update(chunk);
  }
  return hash.digest("hex");
}

async function gzipFile(srcPath, destPath) {
  await pipeline(
    createReadStream(srcPath),
    createGzip({ level: 9 }),
    createWriteStream(destPath)
  );
  const info = await stat(destPath);
  const sha = await sha256File(destPath);
  return { size: info.size, sha256: sha };
}

function runCommand(bin, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, args, { stdio: "inherit" });
    child.on("error", reject);
    child.on("close", (code) => {
      if (code === 0) resolve();
      else reject(new Error(`${bin} 退出码 ${code}`));
    });
  });
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function ensureCachedArtifact(comp, entry, target) {
  await mkdir(cacheDir, { recursive: true });
  const cachedArchive = join(cacheDir, entry.sha256);
  const existingDigest = await sha256File(cachedArchive).catch(() => "");
  if (existingDigest === entry.sha256) {
    console.log(`[bundle] 命中本地校验缓存: ${comp.title} (${entry.version}, ${target})`);
    return cachedArchive;
  }

  await rm(cachedArchive, { force: true });
  const curlBin =
    process.platform === "win32"
      ? join(process.env.SystemRoot || "C:\\Windows", "System32", "curl.exe")
      : "curl";

  let lastErr = null;
  for (let attempt = 1; attempt <= 4; attempt++) {
    const part = `${cachedArchive}.${process.pid}.${attempt}.part`;
    try {
      console.log(
        `[bundle] 正在下载 ${comp.title} (${entry.version}, ${target}) [尝试 ${attempt}/4]...`
      );
      await runCommand(curlBin, [
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "-fsSL",
        "--retry",
        "3",
        "--retry-delay",
        "2",
        "--retry-all-errors",
        "--connect-timeout",
        "20",
        "--max-time",
        "600",
        "-o",

        part,
        entry.url,
      ]);
      const actual = await sha256File(part);
      if (actual !== entry.sha256) {
        throw new Error(
          `${comp.title} SHA-256 校验不匹配: 期望 ${entry.sha256}, 实际 ${actual}`
        );
      }
      await rename(part, cachedArchive).catch(async () => {
        await copyFile(part, cachedArchive);
        await rm(part, { force: true });
      });
      console.log(`[bundle] 已完成并核验摘要: ${comp.title} (${entry.sha256.slice(0, 12)}...)`);
      return cachedArchive;
    } catch (err) {
      lastErr = err;
      await rm(part, { force: true });
      if (attempt < 4) {
        const backoffMs = attempt * 2500;
        console.warn(
          `[bundle] ${comp.title} 下载出现波动 (${err.message})，${backoffMs}ms 后重试...`
        );
        await sleep(backoffMs);
      }
    }
  }
  throw new Error(`${comp.title} 经 4 次尝试下载失败 (${entry.url}): ${lastErr?.message}`);
}

async function extractArchiveToStage(archivePath, sourceUrl, stageDir, compTitle) {
  const isZip = sourceUrl.toLowerCase().endsWith(".zip");
  if (isZip && process.platform === "linux") {
    await runCommand("unzip", ["-q", archivePath, "-d", stageDir]);
    return;
  }
  const tarBin =
    process.platform === "win32"
      ? join(process.env.SystemRoot || "C:\\Windows", "System32", "tar.exe")
      : "tar";
  try {
    await runCommand(tarBin, ["-xf", archivePath, "-C", stageDir]);
  } catch (err) {
    if (isZip && process.platform === "win32") {
      await runCommand("powershell.exe", [
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$ProgressPreference = 'SilentlyContinue'; Expand-Archive -LiteralPath $env:TM_ARCHIVE -DestinationPath $env:TM_STAGE -Force",
      ]);
    } else {
      throw new Error(`${compTitle} 解包失败: ${err.message}`);
    }
  }
}

function componentAssetName(id, version, target, filename, compression) {
  const safeVer = version.replace(/[^A-Za-z0-9._-]/g, "_");
  const safeFile = filename.replace(/[^A-Za-z0-9._-]/g, "_");
  return `component-${id}-${safeVer}-${target}-${safeFile}${compression === "gzip" ? ".gz" : ""}`;
}

async function prepare() {
  const args = process.argv.slice(2);
  const stub = args.includes("--stub");
  const mode = resolveMode(args);
  const target = resolveTarget(args);
  const exportDir = argValue(args, "--export-components");
  const downloadBaseUrl =
    argValue(args, "--download-base-url") ||
    process.env.MATRIX_SETUP_DOWNLOAD_BASE_URL ||
    "https://www.token-matrix.com";
  const catalog = JSON.parse(await readFile(catalogPath, "utf8"));

  // 先彻底清空上一次其他目标架构或模式留下的 payload 目录，确保单文件安装包纯净无冗余。
  await rm(payloadDir, { recursive: true, force: true });
  await mkdir(bundleDir, { recursive: true });
  if (mode === "offline") {
    await mkdir(payloadDir, { recursive: true });
  }

  const entries = Object.entries(catalog.components).map(([id, comp]) => {
    const entry = comp.targets[target];
    if (!entry) {
      throw new Error(`组件 ${id} 暂未定义目标架构 ${target}`);
    }
    return { id, comp, entry };
  });

  const manifest = {
    schemaVersion: mode === "thin" ? 2 : 1,
    target,
    mode,
    stub,
    downloadBaseUrl,
    generatedAt: new Date().toISOString(),
    components: {},
  };

  const exportedTargetMap = {};
  const targetExportDir = exportDir ? join(exportDir, target) : "";
  if (targetExportDir) {
    await rm(targetExportDir, { recursive: true, force: true });
    await mkdir(targetExportDir, { recursive: true });
  }

  if (stub) {
    for (const { id, comp, entry } of entries) {
      const placeholder = `STUB:${id}:${target}:${entry.version}\n`;
      const stubDigest = createHash("sha256").update(placeholder).digest("hex");
      const rawSize = Buffer.byteLength(placeholder, "utf8");
      const compression = mode === "thin" && comp.kind === "cli" ? "gzip" : "none";
      const normalizedFormat = entry.format === "archive_binary" ? "binary" : entry.format;

      let relativePath = "";
      if (mode === "offline") {
        const compDir = join(payloadDir, id);
        await mkdir(compDir, { recursive: true });
        await writeFile(join(compDir, entry.filename), placeholder, "utf8");
        relativePath = `payload/${id}/${entry.filename}`;
      }

      let compressedSha = stubDigest;
      let compressedSize = rawSize;
      const assetName = componentAssetName(id, entry.version, target, entry.filename, compression);
      if (targetExportDir) {
        const tmpRaw = join(targetExportDir, `.${id}.raw`);
        await writeFile(tmpRaw, placeholder, "utf8");
        const destAsset = join(targetExportDir, assetName);
        if (compression === "gzip") {
          const gz = await gzipFile(tmpRaw, destAsset);
          compressedSha = gz.sha256;
          compressedSize = gz.size;
        } else {
          await copyFile(tmpRaw, destAsset);
        }
        await rm(tmpRaw, { force: true });
        exportedTargetMap[id] = {
          id,
          title: comp.title,
          kind: comp.kind,
          version: entry.version,
          minimumVersion: comp.minimumVersion,
          format: normalizedFormat,
          filename: entry.filename,
          assetName,
          sha256: stubDigest,
          size: rawSize,
          compression,
          compressedSha256: compressedSha,
          compressedSize,
          upstreamUrl: entry.url,
        };
      }

      manifest.components[id] = {
        id,
        title: comp.title,
        kind: comp.kind,
        version: entry.version,
        minimumVersion: comp.minimumVersion,
        format: normalizedFormat,
        relativePath,
        filename: entry.filename,
        sha256: stubDigest,
        size: rawSize,
        compression,
        compressedSha256: compressedSha,
        compressedSize,
        upstreamUrl: entry.url,
      };
    }

    await writeFile(
      join(bundleDir, "bundle-manifest.json"),
      JSON.stringify(manifest, null, 2) + "\n",
      "utf8"
    );
    if (targetExportDir) {
      await writeFile(
        join(targetExportDir, "target-components.json"),
        JSON.stringify({ target, generatedAt: manifest.generatedAt, components: exportedTargetMap }, null, 2) + "\n",
        "utf8"
      );
    }
    console.log(`[bundle] 已生成 ${target} 清单 (mode=${mode}, 开发占位模式)`);
    return;
  }

  // 5 大官方制品并发下载并校验 SHA-256
  const cachedMap = new Map();
  await Promise.all(
    entries.map(async ({ id, comp, entry }) => {
      const archive = await ensureCachedArtifact(comp, entry, target);
      cachedMap.set(id, archive);
    })
  );

  const scratchRoot = mode === "thin" ? await mkdtemp(join(cacheDir, `thin-stage-${target}-`)) : "";
  try {
    for (const { id, comp, entry } of entries) {
      const compDir = mode === "offline" ? join(payloadDir, id) : join(scratchRoot, id);
      await mkdir(compDir, { recursive: true });
      const destFile = join(compDir, entry.filename);
      const cachedArchive = cachedMap.get(id);

      if (entry.format === "archive_binary") {
        const stage = await mkdtemp(join(cacheDir, `extract-${id}-`));
        try {
          process.env.TM_ARCHIVE = cachedArchive;
          process.env.TM_STAGE = stage;
          await extractArchiveToStage(cachedArchive, entry.url, stage, comp.title);
          await copyFile(join(stage, entry.archiveMember), destFile);
          if (Array.isArray(entry.extraMembers)) {
            for (const extra of entry.extraMembers) {
              await copyFile(join(stage, extra), join(compDir, basename(extra)));
            }
          }
        } finally {
          delete process.env.TM_ARCHIVE;
          delete process.env.TM_STAGE;
          await rm(stage, { recursive: true, force: true });
        }
      } else {
        await copyFile(cachedArchive, destFile);
      }

      if (!target.startsWith("windows-") && (comp.kind === "cli" || entry.format === "appimage")) {
        await chmod(destFile, 0o755);
      }

      const rawInfo = await stat(destFile);
      const finalSha = await sha256File(destFile);
      const normalizedFormat = entry.format === "archive_binary" ? "binary" : entry.format;

      // CLI 二进制（claude/agy/codex）在 thin 模式下采用 gzip -9 预压缩（实测可削减 50%-65% 流量）；
      // 桌面安装包（.msi/.dmg/.exe/.AppImage）本身已高度压缩，保持原样直传。
      const compression = mode === "thin" && comp.kind === "cli" ? "gzip" : "none";
      const assetName = componentAssetName(id, entry.version, target, entry.filename, compression);
      let compressedSha = finalSha;
      let compressedSize = rawInfo.size;

      if (mode === "thin") {
        const exportOut = targetExportDir
          ? join(targetExportDir, assetName)
          : join(scratchRoot, assetName);
        if (compression === "gzip") {
          const gz = await gzipFile(destFile, exportOut);
          compressedSha = gz.sha256;
          compressedSize = gz.size;
          console.log(
            `[bundle] 预压缩 ${comp.title} (${target}): ${(rawInfo.size / 1048576).toFixed(1)} MiB -> ${(compressedSize / 1048576).toFixed(1)} MiB (${((compressedSize * 100) / rawInfo.size).toFixed(1)}%)`
          );
        } else if (targetExportDir) {
          await copyFile(destFile, exportOut);
        }

        if (targetExportDir) {
          exportedTargetMap[id] = {
            id,
            title: comp.title,
            kind: comp.kind,
            version: entry.version,
            minimumVersion: comp.minimumVersion,
            format: normalizedFormat,
            filename: entry.filename,
            assetName,
            sha256: finalSha,
            size: rawInfo.size,
            compression,
            compressedSha256: compressedSha,
            compressedSize,
            upstreamUrl: entry.url,
          };
        }
      }

      manifest.components[id] = {
        id,
        title: comp.title,
        kind: comp.kind,
        version: entry.version,
        minimumVersion: comp.minimumVersion,
        format: normalizedFormat,
        relativePath: mode === "offline" ? `payload/${id}/${entry.filename}` : "",
        filename: entry.filename,
        sha256: finalSha,
        size: rawInfo.size,
        compression,
        compressedSha256: compressedSha,
        compressedSize,
        upstreamUrl: entry.url,
      };
    }
  } finally {
    if (scratchRoot) {
      await rm(scratchRoot, { recursive: true, force: true });
    }
  }

  await writeFile(
    join(bundleDir, "bundle-manifest.json"),
    JSON.stringify(manifest, null, 2) + "\n",
    "utf8"
  );
  if (targetExportDir) {
    await writeFile(
      join(targetExportDir, "target-components.json"),
      JSON.stringify({ target, generatedAt: manifest.generatedAt, components: exportedTargetMap }, null, 2) + "\n",
      "utf8"
    );
  }
  console.log(
    `[bundle] 已生成 ${target} ${mode === "thin" ? "瘦安装器清单与预压缩组件元数据" : "全量离线制品包与 SHA-256 清单"} (共 ${entries.length} 个原生组件)`
  );
}

await prepare();
