import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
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
    if (typeof params.fakeVersion !== "string" || !params.fakeVersion.trim()) {
      errors.push("fakeVersion 必须为非空字符串");
    }
    return errors;
  },
  async run(ctx, params) {
    const rand = crypto.randomBytes(4).toString("hex");
    const shadowDir = path.join(ctx.tmpDir, `tm-rd-shadow-${rand}`);
    fs.mkdirSync(shadowDir, { recursive: true });
    registerTempDir(ctx, shadowDir);

    const rawName = params.binaryName.trim();
    let scriptPath;

    if (ctx.isWindows) {
      const base = rawName.replace(/\.(exe|cmd|bat)$/i, "");
      scriptPath = path.join(shadowDir, `${base}.cmd`);
      const safeVer = params.fakeVersion.replace(/[\r\n]+/g, " ");
      fs.writeFileSync(scriptPath, `@echo off\r\necho ${safeVer}\r\n`, "utf8");
    } else {
      scriptPath = path.join(shadowDir, rawName);
      const safeVer = escapePosixDoubleQuotes(
        params.fakeVersion.replace(/[\r\n]+/g, " ")
      );
      fs.writeFileSync(scriptPath, `#!/bin/sh\necho "${safeVer}"\n`, "utf8");
      fs.chmodSync(scriptPath, 0o755);
    }

    if (!ctx.prependPathDirs.includes(shadowDir)) {
      ctx.prependPathDirs.push(shadowDir);
    }

    const delimiter = ctx.isWindows ? ";" : ":";
    const currentPath =
      ctx.childEnv.PATH ??
      ctx.childEnv.Path ??
      process.env.PATH ??
      process.env.Path ??
      "";
    ctx.childEnv.PATH = currentPath
      ? `${shadowDir}${delimiter}${currentPath}`
      : shadowDir;

    return {
      ok: true,
      detail: `已在前置 PATH 目录放置遮蔽旧版 CLI: ${scriptPath} (${params.fakeVersion})`,
    };
  },
};

export const isolateComponentCacheBlock = {
  name: "isolate_component_cache",
  phases: ["setup"],
  validate(params = {}) {
    if (
      params.preloadCorrupt !== undefined &&
      typeof params.preloadCorrupt !== "boolean"
    ) {
      return ["preloadCorrupt 必须为布尔值"];
    }
    return [];
  },
  async run(ctx, params = {}) {
    const rand = crypto.randomBytes(4).toString("hex");
    const cacheDir = path.join(ctx.tmpDir, `tm-rd-cache-${rand}`);
    fs.mkdirSync(cacheDir, { recursive: true });
    registerTempDir(ctx, cacheDir);

    ctx.componentCacheDir = cacheDir;
    ctx.childEnv.TOKEN_MATRIX_COMPONENT_CACHE_DIR = cacheDir;

    let note = "";
    if (params.preloadCorrupt) {
      const corruptBytes = Buffer.from("CORRUPTED_COMPONENT_CACHE_PAYLOAD_INVALID_SHA256\n");
      for (const name of [
        "codex-preload-corrupt.gz",
        "claude-preload-corrupt.bin",
        "ccswitch-preload-corrupt.gz",
      ]) {
        fs.writeFileSync(path.join(cacheDir, name), corruptBytes);
      }
      note = "（已预置 3 个损坏缓存文件）";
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
