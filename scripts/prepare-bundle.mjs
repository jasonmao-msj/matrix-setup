import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { createReadStream } from "node:fs";
import { chmod, copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const rootDir = fileURLToPath(new URL("../", import.meta.url));
const catalogPath = join(rootDir, "scripts/bundle-catalog.json");
const bundleDir = join(rootDir, "src-tauri/resources/bundle");
const payloadDir = join(bundleDir, "payload");
const cacheDir = join(rootDir, "src-tauri/target/bundle-cache");

function resolveTarget(args) {
  const idx = args.indexOf("--target");
  if (idx !== -1 && args[idx + 1]) return args[idx + 1];
  const rawPlatform = process.env.TAURI_ENV_PLATFORM || process.platform;
  const rawArch = process.env.TAURI_ENV_ARCH || process.arch;
  const os = { win32: "windows", darwin: "macos", macos: "macos", linux: "linux" }[rawPlatform] || rawPlatform;
  const arch = { x86_64: "x64", aarch64: "arm64" }[rawArch] || rawArch;
  return `${os}-${arch}`;
}

async function sha256File(path) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) {
    hash.update(chunk);
  }
  return hash.digest("hex");
}

async function prepare() {
  const args = process.argv.slice(2);
  const stub = args.includes("--stub");
  const target = resolveTarget(args);
  const catalog = JSON.parse(await readFile(catalogPath, "utf8"));

  await mkdir(payloadDir, { recursive: true });
  const manifest = {
    schemaVersion: 1,
    target,
    stub,
    generatedAt: new Date().toISOString(),
    components: {},
  };

  for (const [id, comp] of Object.entries(catalog.components)) {
    const entry = comp.targets[target];
    if (!entry) {
      throw new Error(`组件 ${id} 暂未定义目标架构 ${target}`);
    }
    const compDir = join(payloadDir, id);
    await mkdir(compDir, { recursive: true });
    const destFile = join(compDir, entry.filename);

    if (stub) {
      const placeholder = `STUB:${id}:${target}:${entry.version}\n`;
      await writeFile(destFile, placeholder, "utf8");
      const stubDigest = createHash("sha256").update(placeholder).digest("hex");
      manifest.components[id] = {
        id,
        title: comp.title,
        kind: comp.kind,
        version: entry.version,
        minimumVersion: comp.minimumVersion,
        format: entry.format === "archive_binary" ? "binary" : entry.format,
        relativePath: `payload/${id}/${entry.filename}`,
        sha256: stubDigest,
      };
      continue;
    }

    await mkdir(cacheDir, { recursive: true });
    const cachedArchive = join(cacheDir, entry.sha256);
    const existingDigest = await sha256File(cachedArchive).catch(() => "");
    if (existingDigest !== entry.sha256) {
      console.log(`[bundle] 正在下载 ${comp.title} (${entry.version}, ${target})...`);
      const part = `${cachedArchive}.part`;
      const dl = spawnSync(
        "curl",
        ["--proto", "=https", "--proto-redir", "=https", "-fsSL", "--retry", "3", "--connect-timeout", "15", "-o", part, entry.url],
        { stdio: "inherit" }
      );
      if (dl.status !== 0) {
        await rm(part, { force: true });
        throw new Error(`${comp.title} 下载失败: ${entry.url}`);
      }
      const actual = await sha256File(part);
      if (actual !== entry.sha256) {
        await rm(part, { force: true });
        throw new Error(`${comp.title} SHA-256 校验失败: 期望 ${entry.sha256}, 实际 ${actual}`);
      }
      await copyFile(part, cachedArchive);
      await rm(part, { force: true });
    }

    if (entry.format === "archive_binary") {
      const stage = await mkdtemp(join(cacheDir, "extract-"));
      try {
        const tarBin = process.platform === "win32" ? join(process.env.SystemRoot || "C:\\Windows", "System32", "tar.exe") : "tar";
        const ex = spawnSync(tarBin, ["-xf", cachedArchive, "-C", stage], { stdio: "inherit" });
        if (ex.status !== 0) throw new Error(`${comp.title} 解包失败`);
        await copyFile(join(stage, entry.archiveMember), destFile);
      } finally {
        await rm(stage, { recursive: true, force: true });
      }
    } else {
      await copyFile(cachedArchive, destFile);
    }

    if (!target.startsWith("windows-") && (comp.kind === "cli" || entry.format === "appimage")) {
      await chmod(destFile, 0o755);
    }

    const finalSha = await sha256File(destFile);
    manifest.components[id] = {
      id,
      title: comp.title,
      kind: comp.kind,
      version: entry.version,
      minimumVersion: comp.minimumVersion,
      format: entry.format === "archive_binary" ? "binary" : entry.format,
      relativePath: `payload/${id}/${entry.filename}`,
      sha256: finalSha,
    };
  }

  await writeFile(join(bundleDir, "bundle-manifest.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");
  console.log(`[bundle] 已生成 ${target} 离线清单 (${stub ? "开发占位模式" : "完整制品模式"})`);
}

await prepare();
