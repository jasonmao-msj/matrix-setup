import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { loadRealThinComponentsCatalog } from "./mock-server.mjs";
import { registerTempDir } from "./snapshot.mjs";

function escapePosixDoubleQuotes(str) {
  return str.replace(/(["\\$`])/g, "\\$1");
}

function isPlainObject(val) {
  return typeof val === "object" && val !== null && !Array.isArray(val);
}

export const setProxyEnvBlock = {
  name: "set_proxy_env",
  phases: ["setup"],
  validate(params = {}) {
    if (typeof params.url !== "string" || !params.url.trim()) {
      return ["url 必须为非空字符串"];
    }
    return [];
  },
  async run(ctx, params) {
    const url = params.url.trim();
    for (const key of [
      "HTTP_PROXY",
      "HTTPS_PROXY",
      "ALL_PROXY",
      "http_proxy",
      "https_proxy",
      "all_proxy",
    ]) {
      ctx.childEnv[key] = url;
    }
    return {
      ok: true,
      detail: `已向子进程环境注入代理变量: ${url}`,
    };
  },
};

export const setConflictEnvBlock = {
  name: "set_conflict_env",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (!isPlainObject(params.vars)) {
      errors.push("vars 必须为键值对对象");
      return errors;
    }
    const entries = Object.entries(params.vars);
    if (entries.length === 0) {
      errors.push("vars 至少需要包含一个环境变量");
      return errors;
    }
    for (const [key, val] of entries) {
      if (!key.trim()) {
        errors.push("vars 存在空环境变量名");
      }
      if (typeof val !== "string") {
        errors.push(`vars.${key} 必须为字符串`);
      }
    }
    return errors;
  },
  async run(ctx, params) {
    const keys = [];
    for (const [key, val] of Object.entries(params.vars)) {
      ctx.childEnv[key] = val;
      keys.push(key);
    }
    return {
      ok: true,
      detail: `已注入冲突环境变量: ${keys.join(", ")}`,
    };
  },
};

function appendShadowDirToWindowsUserPath(ctx, shadowDir) {
  const cleanShadow = shadowDir.replace(/[\\]+$/, "");
  const isRealHost =
    ctx.allowHostMutation &&
    typeof ctx.mockRegQueryOutput !== "string" &&
    path.resolve(ctx.homeDir).toLowerCase() === path.resolve(os.homedir()).toLowerCase();
  if (!isRealHost) {
    return { persisted: false, note: "隔离测试模式跳过真实注册表写入" };
  }

  const query = spawnSync("reg.exe", ["query", "HKCU\\Environment", "/v", "Path"], {
    encoding: "utf8",
    windowsHide: true,
  });
  let regType = "REG_EXPAND_SZ";
  let existing = "";
  if (query.status === 0 && !query.error) {
    const m = (query.stdout || "").match(/^\s*Path\s+(REG_[A-Z0-9_]+)\s+(.*)$/im);
    if (m) {
      regType = m[1].toUpperCase() === "REG_SZ" ? "REG_SZ" : "REG_EXPAND_SZ";
      existing = m[2].replace(/\r?\n$/, "").trim();
    }
  }
  const parts = existing
    .split(";")
    .map((s) => s.trim())
    .filter(Boolean);
  if (!parts.some((p) => p.replace(/[\\]+$/, "").toLowerCase() === cleanShadow.toLowerCase())) {
    parts.push(cleanShadow);
  }
  const nextVal = parts.join(";");
  const add = spawnSync(
    "reg.exe",
    ["add", "HKCU\\Environment", "/v", "Path", "/t", regType, "/d", nextVal, "/f"],
    { encoding: "utf8", windowsHide: true }
  );
  if (add.error || add.status !== 0) {
    throw new Error(
      `写入 HKCU\\Environment\\Path 失败: ${add.error?.message || add.stderr || add.stdout || add.status}`
    );
  }
  return { persisted: true, note: `已追加至 HKCU\\Environment\\Path (${regType})` };
}

function prependShadowDirToUnixProfiles(ctx, shadowDir) {
  const escaped = escapePosixDoubleQuotes(shadowDir);
  const line = `export PATH="${escaped}:$PATH"`;
  const touched = [];
  for (const rel of [".zprofile", ".zshrc", ".bash_profile", ".bashrc", ".profile"]) {
    const filePath = path.join(ctx.homeDir, rel);
    const shouldCreate = ctx.isMacOS
      ? rel === ".zprofile" || rel === ".zshrc"
      : rel === ".bashrc" || rel === ".profile";
    if (!fs.existsSync(filePath) && !shouldCreate) {
      continue;
    }
    const existing = fs.existsSync(filePath) ? fs.readFileSync(filePath, "utf8") : "";
    if (!existing.includes(line)) {
      fs.mkdirSync(path.dirname(filePath), { recursive: true });
      const next = existing ? `${line}\n${existing}` : `${line}\n`;
      fs.writeFileSync(filePath, next, "utf8");
    }
    touched.push(rel);
  }
  return { persisted: true, note: `已写入用户 Shell 配置顶部 (${touched.join(", ")})` };
}

export const placeShadowCliOnPathBlock = {
  name: "place_shadow_cli_on_path",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (
      typeof params.binaryName !== "string" ||
      !params.binaryName.trim() ||
      /[\\/]/.test(params.binaryName)
    ) {
      errors.push("binaryName 必须为不含路径分隔符的非空字符串");
    }
    const copyNode = params.copyNodeExecutable === true;
    if (
      params.copyNodeExecutable !== undefined &&
      typeof params.copyNodeExecutable !== "boolean"
    ) {
      errors.push("copyNodeExecutable 必须为布尔值");
    }
    if (
      params.stashManagedCopy !== undefined &&
      typeof params.stashManagedCopy !== "boolean"
    ) {
      errors.push("stashManagedCopy 必须为布尔值");
    }
    if (!copyNode && (typeof params.fakeVersion !== "string" || !params.fakeVersion.trim())) {
      errors.push("未开启 copyNodeExecutable 时 fakeVersion 必须为非空字符串");
    }
    if (
      params.fakeVersion !== undefined &&
      (typeof params.fakeVersion !== "string" || !params.fakeVersion.trim())
    ) {
      errors.push("fakeVersion 必须为非空字符串");
    }
    if (
      params.persistInUserShell !== undefined &&
      typeof params.persistInUserShell !== "boolean"
    ) {
      errors.push("persistInUserShell 必须为布尔值");
    }
    if (
      params.probeErrorText !== undefined &&
      (typeof params.probeErrorText !== "string" || !params.probeErrorText.trim())
    ) {
      errors.push("probeErrorText 必须为非空字符串");
    }
    return errors;
  },
  async run(ctx, params) {
    const rand = crypto.randomBytes(4).toString("hex");
    const shadowDir = path.join(ctx.tmpDir, `tm-rd-shadow-${rand}`);
    fs.mkdirSync(shadowDir, { recursive: true });
    registerTempDir(ctx, shadowDir);

    const rawName = params.binaryName.trim();
    const base = rawName.replace(/\.(exe|cmd|bat)$/i, "");
    const exeName = ctx.isWindows ? `${base}.exe` : base;

    let stashNote = "";
    if (params.stashManagedCopy) {
      const managedPath = path.join(ctx.managedBinDir, exeName);
      if (fs.existsSync(managedPath)) {
        const stashDir = path.join(ctx.tmpDir, `tm-rd-stash-${rand}`);
        fs.mkdirSync(stashDir, { recursive: true });
        registerTempDir(ctx, stashDir);
        const stashPath = path.join(stashDir, exeName);
        fs.copyFileSync(managedPath, stashPath);
        if (!ctx.isWindows) {
          fs.chmodSync(stashPath, 0o755);
        }
        if (!ctx.stashedManagedBinaries || typeof ctx.stashedManagedBinaries !== "object") {
          ctx.stashedManagedBinaries = {};
        }
        ctx.stashedManagedBinaries[base] = stashPath;
        fs.rmSync(managedPath, { force: true });
        stashNote = `；已暂存并移除受管原文件 ${managedPath}`;
      }
    }

    let scriptPath;
    let descVersion;

    if (params.copyNodeExecutable) {
      scriptPath = path.join(shadowDir, exeName);
      fs.copyFileSync(process.execPath, scriptPath);
      if (!ctx.isWindows) {
        fs.chmodSync(scriptPath, 0o755);
      }
      descVersion = `node-native ${process.version}`;
    } else if (ctx.isWindows) {
      scriptPath = path.join(shadowDir, `${base}.cmd`);
      const safeVer = params.fakeVersion.replace(/[\r\n]+/g, " ");
      if (params.probeErrorText) {
        const safeErr = params.probeErrorText.replace(/[\r\n]+/g, " ");
        // 用旁路文本文件 + type 输出，彻底避开 cmd.exe 对括号/引号/管道符的语法截断
        fs.writeFileSync(path.join(shadowDir, `${base}.ver`), `${safeVer}\r\n`, "utf8");
        fs.writeFileSync(path.join(shadowDir, `${base}.err`), `${safeErr}\r\n`, "utf8");
        fs.writeFileSync(
          scriptPath,
          `@echo off\r\nif "%~1"=="--version" goto :ver\r\nif "%~1"=="-V" goto :ver\r\nif "%~1"=="-v" goto :ver\r\ntype "%~dp0${base}.err" 1>&2\r\nexit /b 1\r\n:ver\r\ntype "%~dp0${base}.ver"\r\nexit /b 0\r\n`,
          "utf8"
        );
      } else {
        fs.writeFileSync(scriptPath, `@echo off\r\necho ${safeVer}\r\n`, "utf8");
      }
      descVersion = params.fakeVersion;
    } else {
      scriptPath = path.join(shadowDir, rawName);
      const escapeSingle = (s) => s.replace(/'/g, "'\\''");
      const safeVer = escapeSingle(params.fakeVersion.replace(/[\r\n]+/g, " "));
      if (params.probeErrorText) {
        const safeErr = escapeSingle(params.probeErrorText.replace(/[\r\n]+/g, " "));
        fs.writeFileSync(
          scriptPath,
          `#!/bin/sh\nif [ "$1" = "--version" ] || [ "$1" = "-V" ] || [ "$1" = "-v" ]; then\n  printf '%s\\n' '${safeVer}'\n  exit 0\nfi\nprintf '%s\\n' '${safeErr}' >&2\nexit 1\n`,
          "utf8"
        );
      } else {
        fs.writeFileSync(scriptPath, `#!/bin/sh\nprintf '%s\\n' '${safeVer}'\n`, "utf8");
      }
      fs.chmodSync(scriptPath, 0o755);
      descVersion = params.fakeVersion;
    }


    if (!ctx.prependPathDirs.includes(shadowDir)) {
      ctx.prependPathDirs.push(shadowDir);
    }

    let persistNote = "";
    if (params.persistInUserShell) {
      if (!Array.isArray(ctx.persistedShadowDirs)) {
        ctx.persistedShadowDirs = [];
      }
      ctx.persistedShadowDirs.push(shadowDir);
      const res = ctx.isWindows
        ? appendShadowDirToWindowsUserPath(ctx, shadowDir)
        : prependShadowDirToUnixProfiles(ctx, shadowDir);
      persistNote = `；${res.note}`;
    }

    return {
      ok: true,
      detail: `已在前置 PATH 目录放置遮蔽旧版 CLI: ${scriptPath} (${descVersion})${stashNote}${persistNote}`,
    };
  },
};

function resolveCurrentBundleTargetKey(ctx) {
  const platform = ctx.platform || (process.platform === "win32" ? "windows" : process.platform === "darwin" ? "macos" : "linux");
  const arch = process.arch === "arm64" ? "arm64" : "x64";
  return `${platform}-${arch}`;
}

export const isolateComponentCacheBlock = {
  name: "isolate_component_cache",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (
      params.preloadCorrupt !== undefined &&
      typeof params.preloadCorrupt !== "boolean"
    ) {
      errors.push("preloadCorrupt 必须为布尔值");
    }
    if (params.components !== undefined) {
      if (
        !Array.isArray(params.components) ||
        params.components.length === 0 ||
        params.components.some((c) => typeof c !== "string" || !c.trim())
      ) {
        errors.push("components 必须为非空字符串数组");
      }
    }
    return errors;
  },
  async run(ctx, params = {}) {
    const rand = crypto.randomBytes(4).toString("hex");
    const cacheDir = path.join(ctx.tmpDir, `tm-rd-cache-${rand}`);
    fs.mkdirSync(cacheDir, { recursive: true });
    registerTempDir(ctx, cacheDir);

    ctx.componentCacheDir = cacheDir;
    ctx.childEnv.TOKEN_MATRIX_COMPONENT_CACHE_DIR = cacheDir;
    ctx.preloadedCorruptFiles = [];

    let note = "";
    if (params.preloadCorrupt) {
      const corruptBytes = Buffer.from("CORRUPTED_COMPONENT_CACHE_PAYLOAD_INVALID_SHA256\n");
      const corruptSha256 = crypto.createHash("sha256").update(corruptBytes).digest("hex");
      const realComponentsDir = ctx.componentsDir || process.env.TM_THIN_COMPONENTS_DIR || "";
      const realTargets = loadRealThinComponentsCatalog(realComponentsDir);
      const targetKey = resolveCurrentBundleTargetKey(ctx);
      const selectedTarget =
        realTargets?.get(targetKey) ||
        (realTargets && realTargets.size === 1 ? Array.from(realTargets.values())[0] : null);

      if (selectedTarget && selectedTarget.components) {
        const wanted = Array.isArray(params.components) && params.components.length > 0
          ? params.components
          : Object.keys(selectedTarget.components);
        for (const compKey of wanted) {
          const meta = selectedTarget.components[compKey];
          if (!meta || typeof meta.sha256 !== "string" || !meta.sha256.trim() || !meta.filename) {
            continue;
          }
          const expectedSha256 = meta.sha256.trim().toLowerCase();
          const entryDir = path.join(cacheDir, expectedSha256);
          fs.mkdirSync(entryDir, { recursive: true });
          const targetFile = path.join(entryDir, meta.filename);
          fs.writeFileSync(targetFile, corruptBytes);
          ctx.preloadedCorruptFiles.push({
            component: compKey,
            path: targetFile,
            expectedSha256,
            corruptSha256,
          });
        }
        note = `（已按真实 <sha256>/<filename> 预置 ${ctx.preloadedCorruptFiles.length} 个损坏缓存文件）`;
      } else {
        for (const name of [
          "codex-preload-corrupt.gz",
          "claude-preload-corrupt.bin",
          "ccswitch-preload-corrupt.gz",
        ]) {
          fs.writeFileSync(path.join(cacheDir, name), corruptBytes);
        }
        note = "（未提供 thin componentsDir，已写入 3 个兜底损坏占位文件）";
      }
    }

    return {
      ok: true,
      detail: `已隔离组件缓存目录: ${cacheDir}${note}`,
    };
  },
};

export const setupEnvBlocks = [
  setProxyEnvBlock,
  setConflictEnvBlock,
  placeShadowCliOnPathBlock,
  isolateComponentCacheBlock,
];
