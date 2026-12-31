#!/usr/bin/env node
/**
 * 发版版本号原子同步工具：
 * 统一同步六处锁步版本号：`package.json`、`package-lock.json`（根与 `packages[""]`）、
 * `src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`src-tauri/crates/tm-media/Cargo.toml`
 * 及 `src-tauri/Cargo.lock` 中 `matrix-setup` / `tm-media` 条目，
 * 确保 `env!("CARGO_PKG_VERSION")` 与发版 Tag 严格一致且 `cargo build --locked` 稳定通过。
 */
import { execFileSync } from "node:child_process";
import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const defaultRepoRoot = path.resolve(__dirname, "..");

const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;

export function normalizeVersionArg(raw) {
  const clean = String(raw ?? "")
    .trim()
    .replace(/^[vV]/, "");
  if (!SEMVER_RE.test(clean)) {
    throw new Error(`版本号格式无效（需为 SemVer，例如 0.5.7）: ${raw}`);
  }
  return clean;
}

export function replaceCargoTomlPackageVersion(tomlText, version) {
  let inPackage = false;
  let replaced = false;
  const lines = tomlText.split(/\r?\n/);
  const out = lines.map((line) => {
    const trimmed = line.trim();
    if (trimmed.startsWith("[")) {
      inPackage = trimmed === "[package]";
      return line;
    }
    if (inPackage && !replaced && /^version\s*=\s*"[^"]*"/.test(trimmed)) {
      replaced = true;
      return line.replace(/version\s*=\s*"[^"]*"/, `version = "${version}"`);
    }
    return line;
  });
  if (!replaced) {
    throw new Error("未在 Cargo.toml 的 [package] 段找到 version 字段");
  }
  return out.join("\n");
}

export async function syncProjectVersion(versionRaw, { repoRoot = defaultRepoRoot, refreshCargoLock = true } = {}) {
  const version = normalizeVersionArg(versionRaw);

  const pkgPath = path.join(repoRoot, "package.json");
  const pkg = JSON.parse(await fs.readFile(pkgPath, "utf8"));
  pkg.version = version;
  await fs.writeFile(pkgPath, `${JSON.stringify(pkg, null, 2)}\n`, "utf8");

  const pkgLockPath = path.join(repoRoot, "package-lock.json");
  try {
    const pkgLock = JSON.parse(await fs.readFile(pkgLockPath, "utf8"));
    pkgLock.version = version;
    if (pkgLock.packages && typeof pkgLock.packages === "object" && pkgLock.packages[""]) {
      pkgLock.packages[""].version = version;
    }
    await fs.writeFile(pkgLockPath, `${JSON.stringify(pkgLock, null, 2)}\n`, "utf8");
  } catch (err) {
    if (err?.code !== "ENOENT") throw err;
  }

  const tauriConfPath = path.join(repoRoot, "src-tauri", "tauri.conf.json");
  const tauriConf = JSON.parse(await fs.readFile(tauriConfPath, "utf8"));
  tauriConf.version = version;
  await fs.writeFile(tauriConfPath, `${JSON.stringify(tauriConf, null, 2)}\n`, "utf8");

  const cargoTomlPath = path.join(repoRoot, "src-tauri", "Cargo.toml");
  const cargoTomlRaw = await fs.readFile(cargoTomlPath, "utf8");
  const cargoTomlNext = replaceCargoTomlPackageVersion(cargoTomlRaw, version);
  await fs.writeFile(cargoTomlPath, cargoTomlNext, "utf8");

  const tmMediaTomlPath = path.join(repoRoot, "src-tauri", "crates", "tm-media", "Cargo.toml");
  let syncedTmMedia = false;
  try {
    const tmMediaRaw = await fs.readFile(tmMediaTomlPath, "utf8");
    const tmMediaNext = replaceCargoTomlPackageVersion(tmMediaRaw, version);
    await fs.writeFile(tmMediaTomlPath, tmMediaNext, "utf8");
    syncedTmMedia = true;
  } catch (err) {
    if (err?.code !== "ENOENT") throw err;
  }

  if (refreshCargoLock) {
    const updateArgs = ["update", "-p", "matrix-setup"];
    if (syncedTmMedia) {
      updateArgs.push("-p", "tm-media");
    }
    updateArgs.push("--offline", "--manifest-path", cargoTomlPath);
    execFileSync("cargo", updateArgs, { stdio: "inherit" });
  }

  return { version };
}

const isMain =
  typeof process.argv[1] === "string" &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;

if (isMain) {
  const idx = process.argv.indexOf("--version");
  const raw = idx !== -1 ? process.argv[idx + 1] : process.argv[2];
  if (!raw) {
    console.error("用法: node scripts/sync-version.mjs --version <x.y.z>");
    process.exit(1);
  }
  const { version } = await syncProjectVersion(raw);
  console.log(
    `[version] 已同步 package.json / package-lock.json / tauri.conf.json / Cargo.toml / crates/tm-media/Cargo.toml / Cargo.lock -> v${version}`,
  );
}
