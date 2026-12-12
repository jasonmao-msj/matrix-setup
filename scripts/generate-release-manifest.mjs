#!/usr/bin/env node
/**
 * 将 GitHub Actions 各平台构建产物规范化重命名为无空格标准文件名，
 * 流式计算 SHA-256，并在瘦安装器模式下合并各平台预压缩组件清单为 `components-manifest.json`，
 * 输出供管理后台与官网自动同步消费的 `release-manifest.json` 与 `SHA256SUMS.txt`。
 */
import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const TARGET_META = {
  "windows-x64": { os: "windows", arch: "x64", format: "nsis", label: "Windows (64-bit)" },
  "windows-arm64": { os: "windows", arch: "arm64", format: "nsis", label: "Windows (ARM64)" },
  "macos-arm64": { os: "macos", arch: "arm64", format: "dmg", label: "macOS (Apple Silicon)" },
  "macos-x64": { os: "macos", arch: "x64", format: "dmg", label: "macOS (Intel)" },
  "linux-x64": { os: "linux", arch: "x64", format: "deb", label: "Linux (x86_64 .deb)" },
  "linux-arm64": { os: "linux", arch: "arm64", format: "deb", label: "Linux (ARM64 .deb)" },
};

function parseArgs(argv) {
  const opts = {
    inputDir: "",
    outputDir: "",
    componentsDir: "",
    bundleMode: "offline",
    repo: process.env.GH_REPO || process.env.GITHUB_REPOSITORY || "jasonmao-msj/matrix-setup",
    tag: "",
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--input-dir") opts.inputDir = argv[++i] || "";
    else if (arg === "--output-dir") opts.outputDir = argv[++i] || "";
    else if (arg === "--components-dir") opts.componentsDir = argv[++i] || "";
    else if (arg === "--bundle-mode") opts.bundleMode = argv[++i] || "offline";
    else if (arg === "--repo") opts.repo = argv[++i] || "";
    else if (arg === "--tag") opts.tag = argv[++i] || "";
  }
  if (!opts.inputDir || !opts.outputDir || !opts.tag) {
    throw new Error(
      "用法: node scripts/generate-release-manifest.mjs --input-dir <dir> --output-dir <dir> --tag <vX.Y.Z> [--repo owner/name] [--bundle-mode thin|offline] [--components-dir <dir>]",
    );
  }
  return opts;
}

function sha256Stream(filePath) {
  return new Promise((resolve, reject) => {
    const hash = createHash("sha256");
    const stream = createReadStream(filePath);
    stream.on("data", (chunk) => hash.update(chunk));
    stream.on("error", reject);
    stream.on("end", () => resolve(hash.digest("hex")));
  });
}

async function collectComponentsManifest({ componentsDir, outputDir, version, checksumLines }) {
  if (!componentsDir) return null;
  let dirEntries;
  try {
    dirEntries = await fs.readdir(componentsDir, { withFileTypes: true });
  } catch (err) {
    if (err && err.code === "ENOENT") return null;
    throw err;
  }

  const targets = {};
  const copiedAssets = new Set();

  for (const entry of dirEntries.sort((a, b) => a.name.localeCompare(b.name))) {
    if (!entry.isDirectory()) continue;
    const candidateDirs = [
      path.join(componentsDir, entry.name),
      // actions/download-artifact creates thin-components-<target>/<target>/target-components.json
      ...(entry.name.startsWith("thin-components-")
        ? [path.join(componentsDir, entry.name, entry.name.slice("thin-components-".length))]
        : []),
    ];

    let targetDir = "";
    let metaPath = "";
    for (const d of candidateDirs) {
      const p = path.join(d, "target-components.json");
      try {
        await fs.access(p);
        targetDir = d;
        metaPath = p;
        break;
      } catch {
        // try next candidate
      }
    }
    if (!metaPath) continue;

    const doc = JSON.parse(await fs.readFile(metaPath, "utf8"));
    const target = doc.target;
    if (!target || !TARGET_META[target]) continue;

    const targetComponents = {};
    for (const [compId, item] of Object.entries(doc.components || {})) {
      if (!item?.assetName) continue;
      const srcAsset = path.join(targetDir, item.assetName);
      const destAsset = path.join(outputDir, item.assetName);
      if (!copiedAssets.has(item.assetName)) {
        await fs.copyFile(srcAsset, destAsset);
        const actualSha = await sha256Stream(destAsset);
        if (item.compressedSha256 && actualSha !== item.compressedSha256) {
          throw new Error(
            `组件资产 ${item.assetName} SHA-256 校验失败（期望 ${item.compressedSha256}，实际 ${actualSha}）`,
          );
        }
        checksumLines.push(`${actualSha}  ${item.assetName}`);
        copiedAssets.add(item.assetName);
      }
      targetComponents[compId] = item;
    }

    if (Object.keys(targetComponents).length > 0) {
      targets[target] = targetComponents;
    }
  }

  if (Object.keys(targets).length === 0) {
    return null;
  }

  const componentsManifest = {
    schemaVersion: 1,
    releaseVersion: version,
    generatedAt: new Date().toISOString(),
    targets,
  };
  const componentsManifestPath = path.join(outputDir, "components-manifest.json");
  await fs.writeFile(
    componentsManifestPath,
    `${JSON.stringify(componentsManifest, null, 2)}\n`,
    "utf8",
  );
  return { componentsManifest, componentsManifestPath };
}

export async function buildReleaseArtifacts({
  inputDir,
  outputDir,
  componentsDir = "",
  bundleMode = "offline",
  repo,
  tag,
  catalogPath = path.join(repoRoot, "scripts", "bundle-catalog.json"),
  tauriConfPath = path.join(repoRoot, "src-tauri", "tauri.conf.json"),
}) {
  const version = tag.replace(/^v/, "");
  const prerelease = /-(alpha|beta|rc|preview|dev)/i.test(version);

  const catalog = JSON.parse(await fs.readFile(catalogPath, "utf8"));
  const tauriConf = JSON.parse(await fs.readFile(tauriConfPath, "utf8"));
  const schemes = tauriConf?.plugins?.["deep-link"]?.desktop?.schemes;
  const scheme = Array.isArray(schemes) && schemes.length > 0 ? schemes[0] : "tokenmatrix";

  const bundledComponents = {};
  for (const [id, comp] of Object.entries(catalog.components || {})) {
    const firstTarget = Object.values(comp.targets || {})[0];
    bundledComponents[id] =
      comp.version || comp.targets?.["windows-x64"]?.version || firstTarget?.version || "";
  }

  await fs.mkdir(outputDir, { recursive: true });
  const entries = await fs.readdir(inputDir, { withFileTypes: true });
  const packages = {};
  const checksumLines = [];

  for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
    if (
      !entry.isDirectory() ||
      (!entry.name.startsWith("offline-installer-") && !entry.name.startsWith("thin-installer-"))
    ) {
      continue;
    }
    const target = entry.name.startsWith("thin-installer-")
      ? entry.name.slice("thin-installer-".length)
      : entry.name.slice("offline-installer-".length);
    const meta = TARGET_META[target];
    if (!meta) {
      throw new Error(`未知安装包构建目标目录: ${entry.name}`);
    }
    const targetDir = path.join(inputDir, entry.name);
    const files = (await fs.readdir(targetDir)).filter((f) => !f.startsWith("."));
    if (files.length !== 1) {
      throw new Error(
        `目标 ${target} 产物目录期望 1 个安装包，实际找到 ${files.length} 个: ${files.join(", ")}`,
      );
    }
    const srcFile = path.join(targetDir, files[0]);
    const ext = path.extname(files[0]).replace(/^\./, "").toLowerCase();
    const normalizedName = `token-matrix-setup-${version}-${target}.${ext}`;
    const destFile = path.join(outputDir, normalizedName);

    await fs.copyFile(srcFile, destFile);
    const stat = await fs.stat(destFile);
    const sha256 = await sha256Stream(destFile);

    const targetComponents = {};
    for (const [id, comp] of Object.entries(catalog.components || {})) {
      if (comp.targets?.[target]?.version) {
        targetComponents[id] = comp.targets[target].version;
      }
    }

    packages[target] = {
      target,
      os: meta.os,
      arch: meta.arch,
      format: meta.format,
      label: meta.label,
      fileName: normalizedName,
      size: stat.size,
      sha256,
      downloadUrl: `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${normalizedName}`,
      bundledComponents: targetComponents,
    };
    checksumLines.push(`${sha256}  ${normalizedName}`);
  }

  if (Object.keys(packages).length === 0) {
    throw new Error(`未在 ${inputDir} 下找到任何安装包构建产物`);
  }

  const componentsOut = await collectComponentsManifest({
    componentsDir,
    outputDir,
    version,
    checksumLines,
  });

  const manifest = {
    schemaVersion: 1,
    bundleMode: componentsOut ? "thin" : bundleMode,
    repo,
    tag,
    version,
    prerelease,
    publishedAt: new Date().toISOString(),
    deepLink: {
      scheme,
      connectTemplate: `${scheme}://connect?key={key}`,
    },
    ...(componentsOut ? { componentsManifest: "components-manifest.json" } : {}),
    bundledComponents,
    packages,
  };

  const manifestPath = path.join(outputDir, "release-manifest.json");
  const sumsPath = path.join(outputDir, "SHA256SUMS.txt");
  await fs.writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");
  await fs.writeFile(sumsPath, `${checksumLines.join("\n")}\n`, "utf8");

  return {
    manifest,
    manifestPath,
    sumsPath,
    componentsManifest: componentsOut?.componentsManifest ?? null,
    componentsManifestPath: componentsOut?.componentsManifestPath ?? null,
  };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const opts = parseArgs(process.argv.slice(2));
  const { manifest, manifestPath, componentsManifestPath } = await buildReleaseArtifacts(opts);
  console.log(
    `[release] 已生成 ${manifest.tag} 标准发布清单 (mode=${manifest.bundleMode}, ${Object.keys(manifest.packages).length} 个平台包${componentsManifestPath ? ", 含 components-manifest.json" : ""}) -> ${manifestPath}`,
  );
}
