import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { resolvePathTemplate } from "./paths.mjs";

const UNIX_SHELL_PROFILE_PATHS = [
  "~/.zshrc",
  "~/.bashrc",
  "~/.bash_profile",
  "~/.zprofile",
  "~/.profile",
];

const RETRYABLE_RM_CODES = new Set([
  "EBUSY",
  "EPERM",
  "EACCES",
  "ENOTEMPTY",
  "EMFILE",
  "ENFILE",
]);

function sleepMs(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function appendRemovalDiagnostics(err, targetPath, isWindows) {
  if (!isWindows || !err || typeof err.message !== "string") return;
  try {
    const stat = fs.lstatSync(targetPath);
    if (!stat.isDirectory()) return;
    const remaining = fs
      .readdirSync(targetPath, { withFileTypes: true })
      .slice(0, 12)
      .map((entry) => `${entry.isDirectory() ? "dir" : "file"}:${entry.name}`);
    if (remaining.length > 0) {
      err.message = `${err.message}; 清理时仍存在 ${remaining.length} 项: ${remaining.join(", ")}`;
    }
  } catch {
    // The path may disappear between the failed removal and diagnostics.
  }
}

/**
 * Remove a file or directory tree with progressive async backoff.
 * On Windows, freshly terminated CLI processes and Defender scans often keep a file
 * in DELETE_PENDING state for several seconds, causing `rmdir` to fail with ENOTEMPTY/EBUSY
 * past Node's default sync retry budget.
 */
export async function removePathWithRetry(
  targetPath,
  isWindows,
  {
    delaysMs = [150, 250, 400, 600, 800, 1000, 1200, 1500, 1500, 2000, 2000, 2000, 2000],
    rmImpl = (p) => fs.promises.rm(p, { recursive: true, force: true }),
    skipClearReadonly = false,
  } = {}
) {
  let lastErr = null;
  for (let attempt = 0; attempt <= delaysMs.length; attempt += 1) {
    try {
      if (!skipClearReadonly) {
        clearReadonlyRecursive(targetPath, isWindows);
      }
      await rmImpl(targetPath);
      return;
    } catch (err) {
      if (err && err.code === "ENOENT") {
        return;
      }
      lastErr = err;
      const code = err && typeof err.code === "string" ? err.code : "";
      if (!RETRYABLE_RM_CODES.has(code) || attempt === delaysMs.length) {
        appendRemovalDiagnostics(lastErr, targetPath, isWindows);
        throw lastErr;
      }
      await sleepMs(delaysMs[attempt]);
    }
  }
  if (lastErr) {
    appendRemovalDiagnostics(lastErr, targetPath, isWindows);
    throw lastErr;
  }
}

const RETRYABLE_CP_CODES = new Set([
  "ENOENT",
  "EBUSY",
  "EPERM",
  "EACCES",
  "EMFILE",
  "ENFILE",
]);

export async function copyDirWithRetry(
  srcPath,
  destPath,
  isWindows,
  {
    delaysMs = [200, 400, 800, 1200, 1500],
    cpImpl = (src, dest) =>
      fs.cpSync(src, dest, {
        recursive: true,
        verbatimSymlinks: true,
        force: true,
      }),
  } = {}
) {
  let lastErr = null;
  for (let attempt = 0; attempt <= delaysMs.length; attempt += 1) {
    try {
      cpImpl(srcPath, destPath);
      return;
    } catch (err) {
      lastErr = err;
      const code = err && typeof err.code === "string" ? err.code : "";
      if (!RETRYABLE_CP_CODES.has(code) || attempt === delaysMs.length) {
        throw lastErr;
      }
      try {
        await removePathWithRetry(destPath, isWindows, { delaysMs: [100, 200] });
      } catch {
        // Best-effort cleanup of partial copy before retry
      }
      await sleepMs(delaysMs[attempt]);
    }
  }
  if (lastErr) throw lastErr;
}

function sanitizeTag(raw) {
  return String(raw || "adhoc").replace(/[^A-Za-z0-9._-]+/g, "-").slice(0, 48);
}

function normalizePathKey(targetPath, isWindows) {
  const resolved = path.resolve(targetPath);
  return isWindows ? resolved.toLowerCase() : resolved;
}

export function registerTempDir(ctx, dirPath) {
  if (!dirPath) return;
  if (!Array.isArray(ctx._tempDirs)) {
    ctx._tempDirs = [];
  }
  if (!ctx._tempDirs.includes(dirPath)) {
    ctx._tempDirs.push(dirPath);
  }
  if (ctx.snapshot && Array.isArray(ctx.snapshot.tempDirs)) {
    if (!ctx.snapshot.tempDirs.includes(dirPath)) {
      ctx.snapshot.tempDirs.push(dirPath);
    }
  }
}

function clearReadonlyRecursive(targetPath, isWindows) {
  let stat;
  try {
    stat = fs.lstatSync(targetPath);
  } catch {
    return;
  }

  if (stat.isSymbolicLink()) {
    return;
  }

  if (stat.isDirectory()) {
    if (isWindows) {
      spawnSync("attrib", ["-R", targetPath], { stdio: "ignore" });
    }
    try {
      fs.chmodSync(targetPath, 0o700);
    } catch {
      // Best-effort permission relaxation before cleanup
    }
    let children = [];
    try {
      children = fs.readdirSync(targetPath);
    } catch {
      children = [];
    }
    for (const child of children) {
      clearReadonlyRecursive(path.join(targetPath, child), isWindows);
    }
    return;
  }

  if (isWindows) {
    spawnSync("attrib", ["-R", targetPath], { stdio: "ignore" });
  }
  try {
    fs.chmodSync(targetPath, 0o600);
  } catch {
    // Best-effort permission relaxation before cleanup
  }
}

/**
 * Stop CLI processes that the installer launched without returning a child handle.
 *
 * The desktop process is tracked in `ctx.spawnedChildren`, but the installer can
 * launch the managed CLIs from Rust. On Windows those descendants may outlive the
 * desktop process and keep `$MANAGED_BIN_DIR` open while the next case restores it.
 * Restrict the scan to the test-owned managed directories so unrelated processes
 * are never terminated.
 */
export function terminateManagedProcesses(ctx) {
  if (!ctx?.isWindows || !ctx.cloudMode) {
    return { ok: true, killedCount: 0, detail: "" };
  }

  const roots = [...new Set([ctx.managedBinDir, ctx.codexBinDir].filter(Boolean))]
    .map((raw) => path.resolve(raw).replace(/[\\/]+$/, ""))
    .filter(Boolean);
  if (roots.length === 0) {
    return { ok: true, killedCount: 0, detail: "" };
  }

  if (typeof ctx.terminateManagedProcessesImpl === "function") {
    try {
      const result = ctx.terminateManagedProcessesImpl(roots);
      const killedCount = Number.isFinite(result?.killedCount) ? result.killedCount : 0;
      return {
        ok: result?.ok !== false,
        killedCount,
        detail: result?.detail || `已扫描 ${roots.length} 个受管目录中的残留进程`,
      };
    } catch (err) {
      return {
        ok: false,
        killedCount: 0,
        detail: `受管目录进程清理扫描失败: ${err?.message || String(err)}`,
      };
    }
  }

  const script = String.raw`
$roots = @($env:TM_E2E_MANAGED_ROOTS -split '\|') | Where-Object { $_ -and $_.Trim() }
$rows = @()
try {
  $rows = @(Get-CimInstance Win32_Process -ErrorAction Stop)
} catch {
  Write-Error $_
  exit 2
}
foreach ($row in $rows) {
  $exe = $row.ExecutablePath
  if ([string]::IsNullOrWhiteSpace($exe)) { continue }
  foreach ($root in $roots) {
    $prefix = $root.TrimEnd('\') + '\'
    if ($exe.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
      Stop-Process -Id $row.ProcessId -Force -ErrorAction SilentlyContinue
      Write-Output "$($row.ProcessId) $exe"
      break
    }
  }
}`;
  const result = spawnSync(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script],
    {
      env: { ...process.env, TM_E2E_MANAGED_ROOTS: roots.join("|") },
      encoding: "utf8",
      windowsHide: true,
      timeout: 8_000,
    }
  );
  if (result.error) {
    return {
      ok: false,
      killedCount: 0,
      detail: `受管目录进程清理扫描失败: ${result.error.message}`,
    };
  }
  if (result.status !== 0) {
    const detail = String(result.stderr || result.stdout || `exit=${result.status}`).trim();
    return {
      ok: false,
      killedCount: 0,
      detail: `受管目录进程清理扫描失败: ${detail}`,
    };
  }

  const killedCount = String(result.stdout || "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean).length;
  return {
    ok: true,
    killedCount,
    detail:
      killedCount > 0
        ? `已终止 ${killedCount} 个受管目录残留进程`
        : `已扫描 ${roots.length} 个受管目录，未发现残留进程`,
  };
}

function queryWindowsUserPath(ctx) {
  let stdout = "";
  let ok = false;

  if (typeof ctx.mockRegQueryOutput === "string") {
    stdout = ctx.mockRegQueryOutput;
    ok = true;
  } else {
    const res = spawnSync(
      "reg.exe",
      ["query", "HKCU\\Environment", "/v", "Path"],
      { encoding: "utf8", windowsHide: true }
    );
    ok = res.status === 0 && !res.error;
    stdout = res.stdout || "";
  }

  if (!ok) {
    return { state: "absent" };
  }

  const match = stdout.match(/^\s*Path\s+(REG_[A-Z0-9_]+)\s+(.*)$/im);
  if (!match) {
    return { state: "absent" };
  }

  return {
    state: "present",
    type: match[1].toUpperCase(),
    value: match[2].replace(/\r?\n$/, ""),
  };
}

function restoreWindowsUserPath(saved) {
  if (!saved) return { ok: true, detail: "" };

  if (saved.state === "absent") {
    const res = spawnSync(
      "reg.exe",
      ["delete", "HKCU\\Environment", "/v", "Path", "/f"],
      { encoding: "utf8", windowsHide: true }
    );
    if (res.error) {
      return { ok: false, detail: `删除 Windows Path 注册表项失败: ${res.error.message}` };
    }
    return { ok: true, detail: "已删除新增的 Windows 用户 Path 注册表项" };
  }

  const res = spawnSync(
    "reg.exe",
    [
      "add",
      "HKCU\\Environment",
      "/v",
      "Path",
      "/t",
      saved.type || "REG_EXPAND_SZ",
      "/d",
      saved.value ?? "",
      "/f",
    ],
    { encoding: "utf8", windowsHide: true }
  );
  if (res.error || res.status !== 0) {
    const msg = res.error?.message || res.stderr || res.stdout || `exit=${res.status}`;
    return { ok: false, detail: `还原 Windows Path 注册表项失败: ${msg.trim()}` };
  }
  return { ok: true, detail: `已按原类型 ${saved.type} 还原 Windows 用户 Path` };
}

function ensureSnapshotState(ctx) {
  if (ctx.snapshot) {
    if (!(ctx.snapshot.pathSet instanceof Set)) {
      ctx.snapshot.pathSet = new Set(
        (ctx.snapshot.entries || []).map((e) =>
          normalizePathKey(e.targetPath, ctx.isWindows)
        )
      );
    }
    if (!Array.isArray(ctx.snapshot.tempDirs)) {
      ctx.snapshot.tempDirs = [];
    }
    return ctx.snapshot;
  }

  const rand = crypto.randomBytes(4).toString("hex");
  const backupDir = path.join(
    ctx.tmpDir,
    `tm-rd-snap-${sanitizeTag(ctx.caseId)}-${rand}`
  );
  fs.mkdirSync(backupDir, { recursive: true });

  const initialTempDirs = Array.isArray(ctx._tempDirs) ? [...ctx._tempDirs] : [];
  ctx.snapshot = {
    backupDir,
    entries: [],
    pathSet: new Set(),
    tempDirs: initialTempDirs,
    windowsUserPath: null,
  };
  return ctx.snapshot;
}

export const snapshotHomePathsBlock = {
  name: "snapshot_home_paths",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (!Array.isArray(params.paths) || params.paths.length === 0) {
      errors.push("paths 必须为非空字符串数组");
    } else {
      for (const [idx, item] of params.paths.entries()) {
        if (typeof item !== "string" || !item.trim()) {
          errors.push(`paths[${idx}] 必须为非空字符串`);
        }
      }
    }
    if (
      params.includeUserPath !== undefined &&
      typeof params.includeUserPath !== "boolean"
    ) {
      errors.push("includeUserPath 必须为布尔值");
    }
    return errors;
  },
  async run(ctx, params) {
    const snap = ensureSnapshotState(ctx);
    const rawTargets = [...params.paths];
    // Windows 下 Codex Standalone 二进制位于独立的 $CODEX_BIN_DIR（NTFS Junction 指向 ~/.codex/packages/...），
    // 若仅快照 ~/.codex 而不快照 $CODEX_BIN_DIR，还原后会留下悬空目录联接污染后续 Case。
    if (
      ctx.isWindows &&
      ctx.codexBinDir &&
      rawTargets.some((p) => p === "~/.codex" || p.startsWith("~/.codex/") || p === "$MANAGED_BIN_DIR")
    ) {
      rawTargets.push("$CODEX_BIN_DIR");
    }
    let windowsPathNote = "";

    if (params.includeUserPath) {
      if (ctx.isWindows) {
        if (snap.windowsUserPath === null) {
          snap.windowsUserPath = queryWindowsUserPath(ctx);
          windowsPathNote =
            snap.windowsUserPath.state === "absent"
              ? "；Windows 用户 Path 原状态=absent"
              : `；已快照 Windows 用户 Path (${snap.windowsUserPath.type})`;
        }
      } else {
        rawTargets.push(...UNIX_SHELL_PROFILE_PATHS);
      }
    }

    let addedCount = 0;
    let skippedDupCount = 0;

    for (const rawPath of rawTargets) {
      const targetPath = resolvePathTemplate(rawPath, ctx);
      const key = normalizePathKey(targetPath, ctx.isWindows);
      if (snap.pathSet.has(key)) {
        skippedDupCount += 1;
        continue;
      }
      snap.pathSet.add(key);

      let stat = null;
      try {
        stat = fs.lstatSync(targetPath);
      } catch (err) {
        if (err && err.code === "ENOENT") {
          stat = null;
        } else {
          throw err;
        }
      }

      if (!stat) {
        snap.entries.push({
          targetPath,
          existed: false,
          kind: null,
          mode: null,
          symlinkTarget: null,
          backupPath: null,
        });
        addedCount += 1;
        continue;
      }

      if (stat.isSymbolicLink()) {
        const symlinkTarget = fs.readlinkSync(targetPath);
        let symlinkType = "file";
        try {
          if (fs.statSync(targetPath).isDirectory()) {
            symlinkType = "junction";
          }
        } catch {
          // 悬空链接：若目标或自身无文件扩展名（例如 Codex .../current 或 .../Codex/bin 目录联接），在 Windows 按 junction 还原
          if (path.extname(targetPath) === "" && path.extname(symlinkTarget.replace(/[\\/]+$/, "")) === "") {
            symlinkType = "junction";
          }
        }
        snap.entries.push({
          targetPath,
          existed: true,
          kind: "symlink",
          symlinkType,
          mode: stat.mode,
          symlinkTarget,
          backupPath: null,
        });
        addedCount += 1;
        continue;
      }

      const backupPath = path.join(snap.backupDir, `entry-${snap.entries.length}`);
      if (stat.isDirectory()) {
        await copyDirWithRetry(targetPath, backupPath, ctx.isWindows);
        snap.entries.push({
          targetPath,
          existed: true,
          kind: "dir",
          mode: stat.mode,
          symlinkTarget: null,
          backupPath,
        });
        addedCount += 1;
        continue;
      }

      fs.copyFileSync(targetPath, backupPath);
      snap.entries.push({
        targetPath,
        existed: true,
        kind: "file",
        mode: stat.mode,
        symlinkTarget: null,
        backupPath,
      });
      addedCount += 1;
    }

    return {
      ok: true,
      detail: `已新增快照 ${addedCount} 项（去重跳过 ${skippedDupCount} 项，累计 ${snap.entries.length} 项）${windowsPathNote}`,
    };
  },
};

export const restoreHomeSnapshotBlock = {
  name: "restore_home_snapshot",
  phases: ["cleanup"],
  validate(params = {}) {
    if (params !== undefined && (typeof params !== "object" || params === null || Array.isArray(params))) {
      return ["params 必须为对象"];
    }
    return [];
  },
  async run(ctx) {
    const errors = [];
    const notes = [];

    // 1. Terminate spawned helper processes first so Windows file handles are released
    if (Array.isArray(ctx.spawnedChildren) && ctx.spawnedChildren.length > 0) {
      const children = ctx.spawnedChildren.splice(0, ctx.spawnedChildren.length);
      for (const child of children) {
        if (!child) continue;
        try {
          if (ctx.isWindows && child.pid) {
            spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
              stdio: "ignore",
              windowsHide: true,
            });
          }
          if (!child.killed) {
            child.kill("SIGKILL");
          }
        } catch (err) {
          errors.push(`终止辅助进程失败: ${err?.message || String(err)}`);
        }
      }
      notes.push(`已终止 ${children.length} 个辅助进程`);
    }

    // The Rust installer may have spawned a CLI without leaving a Node child handle.
    // Kill only processes whose executable path is inside the test-managed folders.
    const managedProcessCleanup = terminateManagedProcesses(ctx);
    if (managedProcessCleanup.detail) {
      notes.push(managedProcessCleanup.detail);
    }
    if (managedProcessCleanup.killedCount > 0) {
      // Give Windows a short interval to release image and antivirus handles before
      // the snapshot directory is removed.
      await sleepMs(250);
    }

    // 2. Close mock HTTP servers
    if (ctx.mockGateway && typeof ctx.mockGateway.close === "function") {
      try {
        await ctx.mockGateway.close();
        notes.push("已关闭 Mock 网关");
      } catch (err) {
        errors.push(`关闭 Mock 网关失败: ${err?.message || String(err)}`);
      } finally {
        ctx.mockGateway = null;
      }
    }

    if (ctx.mockDownloadOrigin && typeof ctx.mockDownloadOrigin.close === "function") {
      try {
        await ctx.mockDownloadOrigin.close();
        notes.push("已关闭 Mock 下载源");
      } catch (err) {
        errors.push(`关闭 Mock 下载源失败: ${err?.message || String(err)}`);
      } finally {
        ctx.mockDownloadOrigin = null;
      }
    }

    // 3. Restore snapshotted filesystem entries in reverse order
    const snap = ctx.snapshot;
    const tempDirsToClean = new Set(Array.isArray(ctx._tempDirs) ? ctx._tempDirs : []);
    if (snap && Array.isArray(snap.tempDirs)) {
      for (const d of snap.tempDirs) tempDirsToClean.add(d);
    }

    if (snap) {
      const entries = Array.isArray(snap.entries) ? snap.entries : [];
      for (let i = entries.length - 1; i >= 0; i -= 1) {
        const entry = entries[i];
        try {
          await removePathWithRetry(entry.targetPath, ctx.isWindows);

          if (!entry.existed) {
            continue;
          }

          fs.mkdirSync(path.dirname(entry.targetPath), { recursive: true });

          if (entry.kind === "symlink") {
            const winType =
              entry.symlinkType === "junction" || path.extname(entry.targetPath) === ""
                ? "junction"
                : "file";
            const linkTarget =
              ctx.isWindows && winType === "junction"
                ? path.resolve(path.dirname(entry.targetPath), entry.symlinkTarget)
                : entry.symlinkTarget;
            fs.symlinkSync(
              linkTarget,
              entry.targetPath,
              ctx.isWindows ? winType : undefined
            );
          } else if (entry.kind === "dir") {
            await copyDirWithRetry(entry.backupPath, entry.targetPath, ctx.isWindows);
            if (typeof entry.mode === "number") {
              try {
                fs.chmodSync(entry.targetPath, entry.mode & 0o777);
              } catch {
                // Best-effort mode restoration
              }
            }
          } else {
            fs.copyFileSync(entry.backupPath, entry.targetPath);
            if (typeof entry.mode === "number") {
              try {
                fs.chmodSync(entry.targetPath, entry.mode & 0o777);
              } catch {
                // Best-effort mode restoration
              }
            }
            if (ctx.isWindows && typeof entry.mode === "number" && (entry.mode & 0o200) === 0) {
              spawnSync("attrib", ["+R", entry.targetPath], {
                stdio: "ignore",
                windowsHide: true,
              });
            }
          }
        } catch (err) {
          errors.push(`还原 ${entry.targetPath} 失败: ${err?.message || String(err)}`);
        }
      }
      notes.push(`已还原 ${entries.length} 条路径快照`);

      // 4. Restore Windows User Path registry value if snapshotted
      if (snap.windowsUserPath && ctx.isWindows) {
        const regRes = restoreWindowsUserPath(snap.windowsUserPath);
        if (!regRes.ok) {
          errors.push(regRes.detail);
        } else if (regRes.detail) {
          notes.push(regRes.detail);
        }
      }

      // 5. Clean backup directory
      if (snap.backupDir) {
        try {
          await removePathWithRetry(snap.backupDir, ctx.isWindows);
        } catch (err) {
          errors.push(`清理快照临时目录失败: ${err?.message || String(err)}`);
        }
      }

      ctx.snapshot = null;
    }

    // 6. Clean temp dirs created by setup-env blocks
    for (const dirPath of tempDirsToClean) {
      try {
        await removePathWithRetry(dirPath, ctx.isWindows);
      } catch (err) {
        errors.push(`清理临时目录 ${dirPath} 失败: ${err?.message || String(err)}`);
      }
    }
    if (Array.isArray(ctx._tempDirs)) {
      ctx._tempDirs.length = 0;
    }

    if (errors.length > 0) {
      return {
        ok: false,
        detail: `${notes.join("；")}${notes.length ? "；" : ""}错误: ${errors.join(" | ")}`,
      };
    }

    return {
      ok: true,
      detail: notes.length > 0 ? notes.join("；") : "无待还原快照与临时资源",
    };
  },
};

export const snapshotBlocks = [snapshotHomePathsBlock, restoreHomeSnapshotBlock];
