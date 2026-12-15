#!/usr/bin/env node
/**
 * Windows Authenticode 签名包装器，供 Tauri `bundle.windows.signCommand` 在 CI 中调用。
 *
 * 覆盖对象：
 * - 主程序 `matrix-setup.exe`
 * - NSIS 内置/附加插件 DLL（并在签名 `NSISdl.dll` 时顺带补签同目录未签名的 `LangDLL.dll`，覆盖多语言卸载器）
 * - NSIS 卸载器 `uninstall.exe`（通过 `!uninstfinalize` 回调）
 * - 最终 NSIS 单文件安装包 `.exe`
 *
 * 凭据严格从环境变量读取（`WIN_CERT_PFX_PATH` / `WIN_CERT_PWD`），不写入配置文件、命令行或 `installer.nsi`。
 */

import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

export const DEFAULT_TIMESTAMP_URL = "http://timestamp.digicert.com";
const DEFAULT_MAX_ATTEMPTS = 3;
const DEFAULT_RETRY_DELAY_MS = 2000;

export function buildSignToolArgs({
  targetPath,
  pfxPath,
  pfxPwd = "",
  timestampUrl = DEFAULT_TIMESTAMP_URL,
}) {
  if (!targetPath) {
    throw new Error("缺少待签名的目标文件路径");
  }
  if (!pfxPath) {
    throw new Error("缺少 WIN_CERT_PFX_PATH 证书路径");
  }
  const args = ["sign", "/f", pfxPath];
  if (pfxPwd) {
    args.push("/p", pfxPwd);
  }
  args.push("/fd", "SHA256", "/tr", timestampUrl, "/td", "SHA256", targetPath);
  return args;
}

export function buildVerifyArgs(targetPath, { verbose = false } = {}) {
  return verbose ? ["verify", "/pa", "/v", targetPath] : ["verify", "/pa", targetPath];
}

export function redactSecret(text, secret) {
  if (!text || !secret) return text ?? "";
  return String(text).split(secret).join("***");
}

/**
 * Tauri 2.13 签名 NSIS 插件时会复制内置插件目录但未把 LangDLL.dll 加入签名列表；
 * 多语言 NSIS 卸载器在 un.onInit 会加载 LangDLL.dll，因此在签名 NSISdl.dll 时补查同目录 LangDLL.dll。
 */
export function resolveSiblingLangDll(targetPath, existsFn = existsSync) {
  if (!targetPath) return null;
  if (basename(targetPath).toLowerCase() !== "nsisdl.dll") {
    return null;
  }
  const candidate = join(dirname(targetPath), "LangDLL.dll");
  return existsFn(candidate) ? candidate : null;
}

function defaultRunTool(command, args) {
  return new Promise((resolvePromise) => {
    execFile(command, args, { windowsHide: true, maxBuffer: 8 * 1024 * 1024 }, (err, stdout, stderr) => {
      const code =
        err && typeof err.code === "number"
          ? err.code
          : err
            ? 1
            : 0;
      resolvePromise({
        status: code,
        stdout: stdout ? String(stdout) : "",
        stderr: stderr ? String(stderr) : "",
        errorMessage: err ? String(err.message || err) : "",
      });
    });
  });
}

function defaultSleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

export async function signAndVerifyFile(
  targetPath,
  {
    signtoolPath,
    pfxPath,
    pfxPwd = "",
    timestampUrl = DEFAULT_TIMESTAMP_URL,
    maxAttempts = DEFAULT_MAX_ATTEMPTS,
    retryDelayMs = DEFAULT_RETRY_DELAY_MS,
    runTool = defaultRunTool,
    sleep = defaultSleep,
    existsFn = existsSync,
    log = (line) => process.stdout.write(`${line}\n`),
  },
) {
  if (!targetPath || !existsFn(targetPath)) {
    throw new Error(`待签名文件不存在: ${targetPath || "(empty)"}`);
  }
  if (!pfxPath || !existsFn(pfxPath)) {
    throw new Error(`签名证书文件不存在: ${pfxPath || "(empty)"}`);
  }
  if (!signtoolPath) {
    throw new Error("缺少 WIN_SIGNTOOL_PATH / TAURI_WINDOWS_SIGNTOOL_PATH");
  }

  const signArgs = buildSignToolArgs({ targetPath, pfxPath, pfxPwd, timestampUrl });
  let lastErr = "";

  for (let attempt = 1; attempt <= maxAttempts; attempt += 1) {
    const res = await runTool(signtoolPath, signArgs);
    if (res.status === 0) {
      lastErr = "";
      break;
    }
    const detail = redactSecret(
      [res.stderr, res.stdout, res.errorMessage].filter(Boolean).join(" | ").trim(),
      pfxPwd,
    );
    lastErr = `signtool sign 失败 (attempt ${attempt}/${maxAttempts}, exit ${res.status}): ${detail}`;
    if (attempt < maxAttempts) {
      await sleep(retryDelayMs * attempt);
    }
  }

  if (lastErr) {
    throw new Error(`${lastErr} [file=${targetPath}]`);
  }

  const verifyRes = await runTool(signtoolPath, buildVerifyArgs(targetPath, { verbose: true }));
  if (verifyRes.status !== 0) {
    const detail = redactSecret(
      [verifyRes.stderr, verifyRes.stdout, verifyRes.errorMessage].filter(Boolean).join(" | ").trim(),
      pfxPwd,
    );
    throw new Error(`signtool verify 失败 (exit ${verifyRes.status}) [file=${targetPath}]: ${detail}`);
  }

  log(`[sign] ok: ${targetPath}`);
}

export async function signTargetWithCompanionPlugins(targetPath, options) {
  await signAndVerifyFile(targetPath, options);

  const langDll = resolveSiblingLangDll(targetPath, options.existsFn);
  if (!langDll) {
    return;
  }

  const runTool = options.runTool ?? defaultRunTool;
  const check = await runTool(options.signtoolPath, buildVerifyArgs(langDll, { verbose: false }));
  if (check.status !== 0) {
    await signAndVerifyFile(langDll, options);
  }
}

async function main() {
  const targetArg = process.argv[2];
  if (!targetArg) {
    throw new Error("用法: node scripts/windows-sign.mjs <target-file>");
  }
  const targetPath = resolve(targetArg);
  const pfxPath = (process.env.WIN_CERT_PFX_PATH || "").trim();
  const pfxPwd = process.env.WIN_CERT_PWD || "";
  const signtoolPath = (
    process.env.WIN_SIGNTOOL_PATH ||
    process.env.TAURI_WINDOWS_SIGNTOOL_PATH ||
    "signtool.exe"
  ).trim();
  const timestampUrl = (process.env.WIN_TIMESTAMP_URL || DEFAULT_TIMESTAMP_URL).trim();

  await signTargetWithCompanionPlugins(targetPath, {
    signtoolPath,
    pfxPath,
    pfxPwd,
    timestampUrl,
  });
}

const isDirectRun =
  typeof process.argv[1] === "string" &&
  import.meta.url === pathToFileURL(resolve(process.argv[1])).href;

if (isDirectRun) {
  main().catch((err) => {
    const msg = redactSecret(err instanceof Error ? err.message : String(err), process.env.WIN_CERT_PWD || "");
    process.stderr.write(`[sign] ERROR: ${msg}\n`);
    process.exit(1);
  });
}
