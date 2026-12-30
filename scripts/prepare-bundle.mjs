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
import { createGunzip, createGzip } from "node:zlib";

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

async function gunzipFile(srcGzPath, destPath) {
  await pipeline(
    createReadStream(srcGzPath),
    createGunzip(),
    createWriteStream(destPath)
  );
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

async function ensureCachedArtifact(title, version, sha256, url, target) {
  await mkdir(cacheDir, { recursive: true });
  const cachedArchive = join(cacheDir, sha256);
  const existingDigest = await sha256File(cachedArchive).catch(() => "");
  if (existingDigest === sha256) {
    console.log(`[bundle] 命中本地校验缓存: ${title} (${version}, ${target})`);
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
        `[bundle] 正在下载 ${title} (${version}, ${target}) [尝试 ${attempt}/4]...`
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
        url,
      ]);
      const actual = await sha256File(part);
      if (actual !== sha256) {
        throw new Error(
          `${title} SHA-256 校验不匹配: 期望 ${sha256}, 实际 ${actual}`
        );
      }
      await rename(part, cachedArchive).catch(async () => {
        await copyFile(part, cachedArchive);
        await rm(part, { force: true });
      });
      console.log(`[bundle] 已完成并核验摘要: ${title} (${sha256.slice(0, 12)}...)`);
      return cachedArchive;
    } catch (err) {
      lastErr = err;
      await rm(part, { force: true });
      if (attempt < 4) {
        const backoffMs = attempt * 2500;
        console.warn(
          `[bundle] ${title} 下载出现波动 (${err.message})，${backoffMs}ms 后重试...`
        );
        await sleep(backoffMs);
      }
    }
  }
  throw new Error(`${title} 经 4 次尝试下载失败 (${url}): ${lastErr?.message}`);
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

function companionIdForFilename(filename) {
  return basename(filename)
    .replace(/\.exe$/i, "")
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

function collectCompanionSpecs(entry) {
  const specs = [];
  if (Array.isArray(entry.extraMembers)) {
    for (const member of entry.extraMembers) {
      const filename = basename(member);
      specs.push({
        id: companionIdForFilename(filename),
        filename,
        source: "main_archive",
        archiveMember: member,
      });
    }
  }
  if (Array.isArray(entry.extraArchives)) {
    for (const extra of entry.extraArchives) {
      const filename = basename(extra.filename);
      specs.push({
        id: extra.id || companionIdForFilename(filename),
        filename,
        source: "extra_archive",
        archiveMember: extra.archiveMember,
        url: extra.url,
        sha256: extra.sha256,
      });
    }
  }
  return specs;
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
    return { id, comp, entry, companions: collectCompanionSpecs(entry) };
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
    for (const { id, comp, entry, companions: companionSpecs } of entries) {
      const placeholder = `STUB:${id}:${target}:${entry.version}\n`;
      const stubDigest = createHash("sha256").update(placeholder).digest("hex");
      const rawSize = Buffer.byteLength(placeholder, "utf8");
      const isPrecompressedPackage = entry.format === "codex_package";
      const compression =
        mode === "thin" && comp.kind === "cli" && !isPrecompressedPackage ? "gzip" : "none";
      const normalizedFormat =
        entry.format === "archive_binary" || entry.format === "gz_binary"
          ? "binary"
          : entry.format;

      let relativePath = "";
      const compDir = join(payloadDir, id);
      if (mode === "offline") {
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

      const companionsManifest = [];
      for (const spec of companionSpecs) {
        const compPlaceholder = `STUB:${id}:${spec.id}:${target}:${entry.version}\n`;
        const compDigest = createHash("sha256").update(compPlaceholder).digest("hex");
        const compRawSize = Buffer.byteLength(compPlaceholder, "utf8");
        const compCompression = mode === "thin" ? "gzip" : "none";
        let compRelPath = "";
        if (mode === "offline") {
          await writeFile(join(compDir, spec.filename), compPlaceholder, "utf8");
          compRelPath = `payload/${id}/${spec.filename}`;
        }

        let compCompressedSha = compDigest;
        let compCompressedSize = compRawSize;
        const compAssetName = componentAssetName(
          spec.id,
          entry.version,
          target,
          spec.filename,
          compCompression
        );
        if (targetExportDir) {
          const tmpCompRaw = join(targetExportDir, `.${spec.id}.raw`);
          await writeFile(tmpCompRaw, compPlaceholder, "utf8");
          const destCompAsset = join(targetExportDir, compAssetName);
          if (compCompression === "gzip") {
            const gz = await gzipFile(tmpCompRaw, destCompAsset);
            compCompressedSha = gz.sha256;
            compCompressedSize = gz.size;
          } else {
            await copyFile(tmpCompRaw, destCompAsset);
          }
          await rm(tmpCompRaw, { force: true });
          exportedTargetMap[spec.id] = {
            id: spec.id,
            title: `${comp.title} (${spec.filename})`,
            kind: comp.kind,
            version: entry.version,
            minimumVersion: comp.minimumVersion,
            format: "binary",
            filename: spec.filename,
            assetName: compAssetName,
            sha256: compDigest,
            size: compRawSize,
            compression: compCompression,
            compressedSha256: compCompressedSha,
            compressedSize: compCompressedSize,
            upstreamUrl: spec.url || "",
          };
        }

        companionsManifest.push({
          id: spec.id,
          filename: spec.filename,
          relativePath: compRelPath,
          sha256: compDigest,
          size: compRawSize,
          compression: compCompression,
          compressedSha256: compCompressedSha,
          compressedSize: compCompressedSize,
        });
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
        ...(companionsManifest.length > 0 ? { companions: companionsManifest } : {}),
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

  // 全部官方制品及独立伴随归档并发下载并校验 SHA-256
  const cachedMap = new Map();
  const extraArchiveMap = new Map();
  const downloadJobs = [];
  for (const { id, comp, entry, companions: companionSpecs } of entries) {
    downloadJobs.push(
      ensureCachedArtifact(comp.title, entry.version, entry.sha256, entry.url, target).then(
        (archive) => cachedMap.set(id, archive)
      )
    );
    for (const spec of companionSpecs) {
      if (spec.source === "extra_archive") {
        downloadJobs.push(
          ensureCachedArtifact(
            `${comp.title} (${spec.filename})`,
            entry.version,
            spec.sha256,
            spec.url,
            target
          ).then((archive) => extraArchiveMap.set(`${id}:${spec.id}`, archive))
        );
      }
    }
  }
  await Promise.all(downloadJobs);

  const scratchRoot = mode === "thin" ? await mkdtemp(join(cacheDir, `thin-stage-${target}-`)) : "";
  try {
    for (const { id, comp, entry, companions: companionSpecs } of entries) {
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
          for (const spec of companionSpecs) {
            if (spec.source === "main_archive") {
              await copyFile(join(stage, spec.archiveMember), join(compDir, spec.filename));
            }
          }
        } finally {
          delete process.env.TM_ARCHIVE;
          delete process.env.TM_STAGE;
          await rm(stage, { recursive: true, force: true });
        }
      } else if (entry.format === "gz_binary") {
        await gunzipFile(cachedArchive, destFile);
      } else {
        await copyFile(cachedArchive, destFile);
      }

      for (const spec of companionSpecs) {
        if (spec.source !== "extra_archive") continue;
        const extraCached = extraArchiveMap.get(`${id}:${spec.id}`);
        const stage = await mkdtemp(join(cacheDir, `extract-${spec.id}-`));
        try {
          process.env.TM_ARCHIVE = extraCached;
          process.env.TM_STAGE = stage;
          await extractArchiveToStage(
            extraCached,
            spec.url,
            stage,
            `${comp.title} (${spec.filename})`
          );
          await copyFile(join(stage, spec.archiveMember), join(compDir, spec.filename));
        } finally {
          delete process.env.TM_ARCHIVE;
          delete process.env.TM_STAGE;
          await rm(stage, { recursive: true, force: true });
        }
      }

      const isPrecompressedPackage = entry.format === "codex_package";
      if (
        !target.startsWith("windows-") &&
        !isPrecompressedPackage &&
        (comp.kind === "cli" || entry.format === "appimage")
      ) {
        await chmod(destFile, 0o755);
        for (const spec of companionSpecs) {
          await chmod(join(compDir, spec.filename), 0o755);
        }
      }

      const rawInfo = await stat(destFile);
      const finalSha = await sha256File(destFile);
      const normalizedFormat =
        entry.format === "archive_binary" || entry.format === "gz_binary"
          ? "binary"
          : entry.format;

      // 裸 CLI 二进制（claude / agy / grok）在 thin 模式下采用 gzip 预压缩（可削减 50%-65% 流量）；
      // 若上游本身即为 gz_binary（如 grok），thin 导出直接复用上游原样 .gz 使 COS 与上游回退共享完全一致的 wire SHA-256；
      // Codex 官方整包（codex_package = .tar.gz）及桌面安装包（.msi/.dmg/.exe/.AppImage）本身已压缩，保持原样直传。
      const compression =
        mode === "thin" && comp.kind === "cli" && !isPrecompressedPackage ? "gzip" : "none";
      const assetName = componentAssetName(id, entry.version, target, entry.filename, compression);
      let compressedSha = finalSha;
      let compressedSize = rawInfo.size;

      if (mode === "thin") {
        const exportOut = targetExportDir
          ? join(targetExportDir, assetName)
          : join(scratchRoot, assetName);
        if (compression === "gzip" && entry.format === "gz_binary") {
          const gzInfo = await stat(cachedArchive);
          if (targetExportDir) {
            await copyFile(cachedArchive, exportOut);
          }
          compressedSha = entry.sha256;
          compressedSize = gzInfo.size;
          console.log(
            `[bundle] 复用上游预压缩 ${comp.title} (${target}): ${(rawInfo.size / 1048576).toFixed(1)} MiB -> ${(compressedSize / 1048576).toFixed(1)} MiB (${((compressedSize * 100) / rawInfo.size).toFixed(1)}%)`
          );
        } else if (compression === "gzip") {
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

      const companionsManifest = [];
      for (const spec of companionSpecs) {
        const compFilePath = join(compDir, spec.filename);
        const compInfo = await stat(compFilePath);
        const compFinalSha = await sha256File(compFilePath);
        const compCompression = mode === "thin" ? "gzip" : "none";
        const compAssetName = componentAssetName(
          spec.id,
          entry.version,
          target,
          spec.filename,
          compCompression
        );
        let compCompressedSha = compFinalSha;
        let compCompressedSize = compInfo.size;

        if (mode === "thin") {
          const compExportOut = targetExportDir
            ? join(targetExportDir, compAssetName)
            : join(scratchRoot, compAssetName);
          const gz = await gzipFile(compFilePath, compExportOut);
          compCompressedSha = gz.sha256;
          compCompressedSize = gz.size;
          console.log(
            `[bundle] 预压缩伴随文件 ${spec.filename} (${target}): ${(compInfo.size / 1048576).toFixed(1)} MiB -> ${(compCompressedSize / 1048576).toFixed(1)} MiB (${((compCompressedSize * 100) / compInfo.size).toFixed(1)}%)`
          );

          if (targetExportDir) {
            exportedTargetMap[spec.id] = {
              id: spec.id,
              title: `${comp.title} (${spec.filename})`,
              kind: comp.kind,
              version: entry.version,
              minimumVersion: comp.minimumVersion,
              format: "binary",
              filename: spec.filename,
              assetName: compAssetName,
              sha256: compFinalSha,
              size: compInfo.size,
              compression: compCompression,
              compressedSha256: compCompressedSha,
              compressedSize: compCompressedSize,
              upstreamUrl: "",
            };
          }
        }

        companionsManifest.push({
          id: spec.id,
          filename: spec.filename,
          relativePath: mode === "offline" ? `payload/${id}/${spec.filename}` : "",
          sha256: compFinalSha,
          size: compInfo.size,
          compression: compCompression,
          compressedSha256: compCompressedSha,
          compressedSize: compCompressedSize,
        });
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
        ...(companionsManifest.length > 0 ? { companions: companionsManifest } : {}),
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
  console.log(`[bundle] 全部 ${entries.length} 大官方制品准备完毕 (${target}, mode=${mode})。`);
}

await prepare();
