import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
export const REAL_DEVICE_ROOT = path.resolve(here, "..");
export const REPO_ROOT = path.resolve(REAL_DEVICE_ROOT, "..", "..");
export const FIXTURES_DIR = path.join(REAL_DEVICE_ROOT, "fixtures");
export const CASES_DIR = path.join(REAL_DEVICE_ROOT, "cases");
export const REPORTS_DIR = path.join(REAL_DEVICE_ROOT, "reports");

export function normalizePlatformName(raw = process.platform) {
  if (raw === "win32" || raw === "windows") return "windows";
  if (raw === "darwin" || raw === "macos") return "macos";
  if (raw === "linux") return "linux";
  return String(raw).toLowerCase();
}

export function defaultManagedBinDir(_platform, homeDir) {
  return path.join(homeDir, ".local", "bin");
}

export function defaultCodexBinDir(platform, homeDir, env = process.env) {
  if (platform === "windows") {
    const localAppData = env.LOCALAPPDATA || path.join(homeDir, "AppData", "Local");
    return path.join(localAppData, "Programs", "OpenAI", "Codex", "bin");
  }
  return path.join(homeDir, ".local", "bin");
}

export function defaultAppLogFile(platform, homeDir, env = process.env) {
  if (platform === "windows") {
    // Tauri app_data_dir() on Windows resolves under Roaming %APPDATA%
    const appData = env.APPDATA || path.join(homeDir, "AppData", "Roaming");
    return path.join(appData, "com.tokenmatrix.setup", "logs", "setup.log");
  }
  if (platform === "macos") {
    return path.join(
      homeDir,
      "Library",
      "Application Support",
      "com.tokenmatrix.setup",
      "logs",
      "setup.log"
    );
  }
  const xdg = env.XDG_DATA_HOME || path.join(homeDir, ".local", "share");
  return path.join(xdg, "com.tokenmatrix.setup", "logs", "setup.log");
}

export function defaultComponentCacheDir(platform, homeDir, env = process.env) {
  if (env.TOKEN_MATRIX_COMPONENT_CACHE_DIR && env.TOKEN_MATRIX_COMPONENT_CACHE_DIR.trim()) {
    return env.TOKEN_MATRIX_COMPONENT_CACHE_DIR.trim();
  }
  if (platform === "windows") {
    const localAppData = env.LOCALAPPDATA || path.join(homeDir, "AppData", "Local");
    return path.join(localAppData, "token-matrix-setup", "components");
  }
  if (platform === "macos") {
    return path.join(homeDir, "Library", "Caches", "token-matrix-setup", "components");
  }
  const xdgCache = env.XDG_CACHE_HOME || path.join(homeDir, ".cache");
  return path.join(xdgCache, "token-matrix-setup", "components");
}

/**
 * Create a mutable execution context for running blocks cleanly.
 * Tests can pass isolated homeDir/managedBinDir/appLogFile/componentCacheDir
 * so host user files are never touched.
 */
export function createBlockContext(options = {}) {
  const platform = normalizePlatformName(options.platform || process.platform);
  const env = options.env || process.env;
  const homeDir = options.homeDir || os.homedir();
  const managedBinDir =
    options.managedBinDir || defaultManagedBinDir(platform, homeDir, env);
  const codexBinDir =
    options.codexBinDir || defaultCodexBinDir(platform, homeDir, env);
  const appLogFile =
    options.appLogFile || defaultAppLogFile(platform, homeDir, env);
  const componentCacheDir =
    options.componentCacheDir || defaultComponentCacheDir(platform, homeDir, env);
  const tmpDir = options.tmpDir || os.tmpdir();
  const fixturesDir = options.fixturesDir || FIXTURES_DIR;

  return {
    platform,
    isWindows: platform === "windows",
    isMacOS: platform === "macos",
    homeDir,
    managedBinDir,
    codexBinDir,
    appLogFile,
    componentCacheDir,
    tmpDir,
    fixturesDir,
    repoRoot: options.repoRoot || REPO_ROOT,
    caseId: options.caseId || "adhoc",
    allowHostMutation: Boolean(options.allowHostMutation),
    cloudMode: Boolean(options.cloudMode),
    componentsDir: options.componentsDir || "",
    // Populated by snapshot_home_paths and consumed by restore_home_snapshot
    snapshot: null,
    // Environment variables to inject into the launched installer process
    childEnv: { ...(options.childEnv || {}) },
    // Extra paths prepended to PATH when spawning/verifying
    prependPathDirs: [],
    // Spawned helper processes to terminate in cleanup
    spawnedChildren: [],
    // Started mock servers (gateway / download origin)
    mockGateway: null,
    mockDownloadOrigin: null,
    // Preloaded corrupt component cache entries tracked for post-install replacement assertions
    preloadedCorruptFiles: [],
    // Optional path to MATRIX_SETUP_AUTORUN_RESULT JSON
    autorunResultPath: options.autorunResultPath || null,
    // Byte offset of setup.log captured before this case started (prevents cross-case log bleed)
    logStartOffset: Number.isInteger(options.logStartOffset) ? options.logStartOffset : 0,
    // Optional test override for reg.exe query (unit testing Windows registry assertions on macOS)
    mockRegQueryOutput: options.mockRegQueryOutput ?? null,
    // Collected logs/notes from block runs
    notes: [],
  };
}

/**
 * Resolve cross-platform path placeholders used in case JSON:
 *   ~                     -> ctx.homeDir
 *   $HOME                 -> ctx.homeDir
 *   $MANAGED_BIN_DIR      -> ctx.managedBinDir
 *   $APP_LOG_FILE         -> ctx.appLogFile
 *   $COMPONENT_CACHE_DIR  -> ctx.componentCacheDir
 *   $TMP_DIR              -> ctx.tmpDir
 *   $EXE                  -> ".exe" on Windows, "" on Unix
 */
export function resolvePathTemplate(rawPath, ctx) {
  if (typeof rawPath !== "string" || !rawPath.trim()) {
    throw new Error(`路径参数无效: ${String(rawPath)}`);
  }
  const exe = ctx.isWindows ? ".exe" : "";
  let expanded = rawPath.trim();

  if (expanded === "~") {
    expanded = ctx.homeDir;
  } else if (expanded.startsWith("~/") || expanded.startsWith("~\\")) {
    expanded = path.join(ctx.homeDir, expanded.slice(2));
  }

  expanded = expanded
    .replaceAll("$CODEX_BIN_DIR", ctx.codexBinDir || ctx.managedBinDir)
    .replaceAll("$MANAGED_BIN_DIR", ctx.managedBinDir)
    .replaceAll("$APP_LOG_FILE", ctx.appLogFile)
    .replaceAll("$COMPONENT_CACHE_DIR", ctx.componentCacheDir)
    .replaceAll("$TMP_DIR", ctx.tmpDir)
    .replaceAll("$HOME", ctx.homeDir)
    .replaceAll("$EXE", exe);

  // Normalize separators for the target platform
  return path.normalize(expanded);
}

export function resolveFixturePath(fixtureName, ctx) {
  if (typeof fixtureName !== "string" || !fixtureName.trim()) {
    throw new Error("fixture 名称不能为空");
  }
  if (fixtureName.includes("..") || path.isAbsolute(fixtureName)) {
    throw new Error(`非法的 fixture 相对路径: ${fixtureName}`);
  }
  return path.join(ctx.fixturesDir, fixtureName);
}

export function platformMatches(allowedPlatforms, currentPlatform) {
  if (!Array.isArray(allowedPlatforms) || allowedPlatforms.length === 0) {
    return true;
  }
  return allowedPlatforms.includes(normalizePlatformName(currentPlatform));
}
