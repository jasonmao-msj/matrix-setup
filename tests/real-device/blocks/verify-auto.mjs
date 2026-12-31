import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { isDeepStrictEqual } from "node:util";
import { resolvePathTemplate } from "./paths.mjs";
import { sqliteQueryAll } from "./sqlite-helper.mjs";

const WINDOWS_EXEC_EXTS = new Set([".exe", ".cmd", ".bat", ".com", ".ps1"]);

const APP_TYPE_TO_POINTER_KEY = {
  claude: "currentProviderClaude",
  codex: "currentProviderCodex",
  agy: "currentProviderAgy",
  grokbuild: "currentProviderGrokbuild",
};

function isPlainObject(val) {
  return typeof val === "object" && val !== null && !Array.isArray(val);
}

function readJsonFile(filePath) {
  const raw = fs.readFileSync(filePath, "utf8").replace(/^\uFEFF/, "");
  return JSON.parse(raw);
}

function resolveDotPath(obj, dotPath) {
  const segments = dotPath.split(".");
  let current = obj;
  for (const seg of segments) {
    if (
      current === null ||
      typeof current !== "object" ||
      !Object.prototype.hasOwnProperty.call(current, seg)
    ) {
      return { found: false, value: undefined };
    }
    current = current[seg];
  }
  return { found: true, value: current };
}

function stripTomlComment(line) {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (inDouble) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inDouble = false;
      }
      continue;
    }
    if (inSingle) {
      if (ch === "'") {
        inSingle = false;
      }
      continue;
    }
    if (ch === '"') {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === "#") {
      return line.slice(0, i);
    }
  }
  return line;
}

function normalizeTomlKeySegments(rawKey) {
  const segments = [];
  let buf = "";
  let inSingle = false;
  let inDouble = false;
  let escaped = false;

  for (let i = 0; i < rawKey.length; i += 1) {
    const ch = rawKey[i];
    if (inDouble) {
      if (escaped) {
        buf += ch;
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inDouble = false;
      } else {
        buf += ch;
      }
      continue;
    }
    if (inSingle) {
      if (ch === "'") {
        inSingle = false;
      } else {
        buf += ch;
      }
      continue;
    }
    if (ch === '"') {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === ".") {
      segments.push(buf.trim());
      buf = "";
    } else {
      buf += ch;
    }
  }
  segments.push(buf.trim());
  return segments.filter(Boolean).join(".");
}

function splitTopLevelCommas(inner) {
  const items = [];
  let buf = "";
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  let depth = 0;

  for (let i = 0; i < inner.length; i += 1) {
    const ch = inner[i];
    if (inDouble) {
      buf += ch;
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inDouble = false;
      }
      continue;
    }
    if (inSingle) {
      buf += ch;
      if (ch === "'") inSingle = false;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      buf += ch;
    } else if (ch === "'") {
      inSingle = true;
      buf += ch;
    } else if (ch === "[" || ch === "{") {
      depth += 1;
      buf += ch;
    } else if (ch === "]" || ch === "}") {
      depth -= 1;
      buf += ch;
    } else if (ch === "," && depth === 0) {
      if (buf.trim()) items.push(buf.trim());
      buf = "";
    } else {
      buf += ch;
    }
  }
  if (buf.trim()) items.push(buf.trim());
  return items;
}

function parseTomlValue(raw) {
  const trimmed = raw.trim();
  if (!trimmed) return "";

  if (trimmed.startsWith('"') && trimmed.endsWith('"') && trimmed.length >= 2) {
    try {
      return JSON.parse(trimmed);
    } catch {
      return trimmed.slice(1, -1);
    }
  }
  if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
    return trimmed.slice(1, -1);
  }
  if (trimmed === "true") return true;
  if (trimmed === "false") return false;

  if (/^[+-]?\d[\d_]*$/.test(trimmed)) {
    return Number.parseInt(trimmed.replaceAll("_", ""), 10);
  }
  if (/^[+-]?\d[\d_]*\.\d[\d_]*(?:[eE][+-]?\d[\d_]*)?$/.test(trimmed)) {
    return Number.parseFloat(trimmed.replaceAll("_", ""));
  }

  if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
    const inner = trimmed.slice(1, -1).trim();
    if (!inner) return [];
    return splitTopLevelCommas(inner).map((item) => parseTomlValue(item));
  }

  return trimmed;
}

function findTomlAssignmentIndex(text) {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (inDouble) {
      if (escaped) escaped = false;
      else if (ch === "\\") escaped = true;
      else if (ch === '"') inDouble = false;
    } else if (inSingle) {
      if (ch === "'") inSingle = false;
    } else if (ch === '"') {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === "=") {
      return i;
    }
  }
  return -1;
}

function expandInlineTomlTable(rawValue, prefixKey, allKeys) {
  const trimmed = rawValue.trim();
  if (!(trimmed.startsWith("{") && trimmed.endsWith("}"))) return;
  const inner = trimmed.slice(1, -1).trim();
  if (!inner) return;
  for (const item of splitTopLevelCommas(inner)) {
    const eqIdx = findTomlAssignmentIndex(item);
    if (eqIdx <= 0) continue;
    const subKey = normalizeTomlKeySegments(item.slice(0, eqIdx).trim());
    if (!subKey) continue;
    const subRawVal = item.slice(eqIdx + 1).trim();
    const subFullKey = `${prefixKey}.${subKey}`;
    allKeys.set(subFullKey, parseTomlValue(subRawVal));
    expandInlineTomlTable(subRawVal, subFullKey, allKeys);
  }
}

export function parseSimpleToml(rawText) {
  const topKeys = new Map();
  const allKeys = new Map();
  let currentSection = "";

  const lines = rawText.replace(/^\uFEFF/, "").split(/\r?\n/);
  for (const rawLine of lines) {
    const cleaned = stripTomlComment(rawLine).trim();
    if (!cleaned) continue;

    // [[array.table]]
    if (cleaned.startsWith("[[") && cleaned.endsWith("]]")) {
      currentSection = normalizeTomlKeySegments(cleaned.slice(2, -2).trim());
      continue;
    }

    // [section.sub]
    if (cleaned.startsWith("[") && cleaned.endsWith("]")) {
      currentSection = normalizeTomlKeySegments(cleaned.slice(1, -1).trim());
      continue;
    }

    // key = value (split on first '=' outside quotes)
    const eqIdx = findTomlAssignmentIndex(cleaned);
    if (eqIdx <= 0) continue;

    const keyPart = normalizeTomlKeySegments(cleaned.slice(0, eqIdx).trim());
    const rawValStr = cleaned.slice(eqIdx + 1);
    const valPart = parseTomlValue(rawValStr);
    if (!keyPart) continue;

    const fullKey = currentSection ? `${currentSection}.${keyPart}` : keyPart;
    if (!currentSection) {
      topKeys.set(keyPart, valPart);
    }
    allKeys.set(fullKey, valPart);
    expandInlineTomlTable(rawValStr, fullKey, allKeys);
  }

  return { topKeys, allKeys };
}

function normalizeWinPathEntry(entry) {
  return String(entry || "")
    .trim()
    .replace(/\//g, "\\")
    .replace(/\\+$/, "")
    .toLowerCase();
}

/**
 * Pure parser for `reg.exe query HKCU\Environment /v Path` output,
 * exported for cross-platform unit testing.
 */
export function parseWindowsRegPathQuery(stdout, expectContains) {
  const text = String(stdout || "");
  const match = text.match(/^\s*Path\s+(REG_[A-Z0-9_]+)\s+(.*)$/im);
  if (!match) {
    return {
      ok: false,
      type: null,
      value: "",
      entries: [],
      detail: "未在 reg.exe 输出中解析到 HKCU\\Environment\\Path",
    };
  }

  const type = match[1].toUpperCase();
  const value = match[2].replace(/\r?\n$/, "").trim();
  const entries = value
    .split(";")
    .map((s) => s.trim())
    .filter(Boolean);

  const failures = [];
  if (type !== "REG_EXPAND_SZ") {
    failures.push(`注册表值类型应为 REG_EXPAND_SZ，实际为 ${type}`);
  }

  const needle = normalizeWinPathEntry(expectContains);
  const matchedEntries = entries.filter((e) => {
    const norm = normalizeWinPathEntry(e);
    return norm === needle || norm.includes(needle);
  });

  if (matchedEntries.length === 0) {
    failures.push(`用户 Path 中未包含预期受管目录: ${expectContains}`);
  } else if (matchedEntries.length > 1) {
    failures.push(
      `用户 Path 中存在 ${matchedEntries.length} 条重复受管目录条目 (${expectContains})`
    );
  }

  // Also check exact normalized duplicates among matched entries
  const seen = new Set();
  const dupes = [];
  for (const e of entries) {
    const norm = normalizeWinPathEntry(e);
    if (norm.includes(needle) && seen.has(norm)) {
      dupes.push(e);
    }
    seen.add(norm);
  }
  if (dupes.length > 0 && matchedEntries.length <= 1) {
    failures.push(`存在重复目录项: ${dupes.join(", ")}`);
  }

  if (failures.length > 0) {
    return {
      ok: false,
      type,
      value,
      entries,
      detail: failures.join("；"),
    };
  }

  return {
    ok: true,
    type,
    value,
    entries,
    detail: `Windows 用户 Path 类型=${type}，且唯一包含 ${expectContains}`,
  };
}

function redactSecretToken(token) {
  const s = String(token || "");
  if (s.length <= 8) return "***";
  return `${s.slice(0, 4)}***${s.slice(-2)}`;
}

function isExecutableCandidate(filePath, isWindows) {
  let stat;
  try {
    stat = fs.statSync(filePath);
  } catch {
    return false;
  }
  if (!stat.isFile()) return false;
  if (isWindows) {
    const ext = path.extname(filePath).toLowerCase();
    return WINDOWS_EXEC_EXTS.has(ext);
  }
  return (stat.mode & 0o111) !== 0;
}

function findFirstExecutableInDirs(dirs, binaryName, isWindows) {
  const hasKnownExt =
    isWindows && WINDOWS_EXEC_EXTS.has(path.extname(binaryName).toLowerCase());
  const candidates = isWindows
    ? hasKnownExt
      ? [binaryName]
      : [
          `${binaryName}.exe`,
          `${binaryName}.cmd`,
          `${binaryName}.bat`,
          binaryName,
        ]
    : [binaryName];

  for (const dir of dirs) {
    if (!dir) continue;
    for (const name of candidates) {
      const full = path.join(dir, name);
      if (isExecutableCandidate(full, isWindows)) {
        return full;
      }
    }
  }
  return null;
}

function evaluateUnixShellPathDirs(ctx) {
  const profiles = [".zprofile", ".zshrc", ".bash_profile", ".bashrc", ".profile"]
    .map((rel) => path.join(ctx.homeDir, rel))
    .filter((p) => fs.existsSync(p));
  if (profiles.length === 0) {
    return [];
  }

  // Prefer the shell whose profile files actually exist in isolated HOME:
  // - On macOS, default user shells use zsh (.zprofile/.zshrc), even when CI runners set SHELL=/bin/bash.
  // - On Linux, prefer login bash/zsh matching Rust's resolve_first_in_user_shell.
  const hasZshProfile =
    fs.existsSync(path.join(ctx.homeDir, ".zshrc")) ||
    fs.existsSync(path.join(ctx.homeDir, ".zprofile"));
  const envShell = (process.env.SHELL || "").trim();
  let shellBin;
  if (ctx.isMacOS && hasZshProfile && fs.existsSync("/bin/zsh")) {
    shellBin = "/bin/zsh";
  } else if (envShell && fs.existsSync(envShell) && !envShell.endsWith("/fish")) {
    shellBin = envShell;
  } else if (ctx.isMacOS && fs.existsSync("/bin/zsh")) {
    shellBin = "/bin/zsh";
  } else if (fs.existsSync("/bin/bash")) {
    shellBin = "/bin/bash";
  } else if (fs.existsSync("/bin/zsh")) {
    shellBin = "/bin/zsh";
  } else {
    shellBin = "/bin/sh";
  }
  const script =
    shellBin.endsWith("zsh")
      ? '[ -f "$HOME/.zprofile" ] && . "$HOME/.zprofile" >/dev/null 2>&1; [ -f "$HOME/.zshrc" ] && . "$HOME/.zshrc" >/dev/null 2>&1; printf "\\n__TM_PATH__=%s\\n" "$PATH"'
      : '[ -f "$HOME/.profile" ] && . "$HOME/.profile" >/dev/null 2>&1; [ -f "$HOME/.bash_profile" ] && . "$HOME/.bash_profile" >/dev/null 2>&1; [ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc" >/dev/null 2>&1; printf "\\n__TM_PATH__=%s\\n" "$PATH"';

  // Use interactive flag `-ic` on bash/zsh so Ubuntu's default `~/.bashrc` non-interactive guard
  // (`case $- in *i*) ;; *) return;; esac`) does not skip the appended token-matrix PATH block.
  const shellArgs =
    shellBin.endsWith("bash") || shellBin.endsWith("zsh")
      ? ["-ic", script]
      : ["-c", script];

  const res = spawnSync(shellBin, shellArgs, {
    encoding: "utf8",
    timeout: 5000,
    stdio: ["ignore", "pipe", "pipe"],
    env: {
      HOME: ctx.homeDir,
      PATH: "/usr/bin:/bin:/usr/sbin:/sbin",
    },
  });
  if (!res.error && res.status === 0 && typeof res.stdout === "string") {
    const markerLine = res.stdout
      .split(/\r?\n/)
      .reverse()
      .find((line) => line.startsWith("__TM_PATH__="));
    const rawPath = markerLine ? markerLine.slice("__TM_PATH__=".length).trim() : "";
    if (rawPath) {
      return rawPath
        .split(":")
        .map((s) => s.trim())
        .filter(Boolean);
    }
  }
  return [];
}

function escapeGlobToRegex(globPattern) {
  const escaped = globPattern
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, ".*")
    .replace(/\?/g, ".");
  return new RegExp(`^${escaped}$`, "i");
}

function readWindowsRegistryPathDirs(ctx) {
  let stdout = "";
  if (typeof ctx.mockRegQueryOutput === "string") {
    stdout = ctx.mockRegQueryOutput;
  } else {
    const res = spawnSync(
      "reg.exe",
      ["query", "HKCU\\Environment", "/v", "Path"],
      { encoding: "utf8", windowsHide: true }
    );
    if (res.error || res.status !== 0) return [];
    stdout = res.stdout || "";
  }
  const match = stdout.match(/^\s*Path\s+REG_[A-Z0-9_]+\s+(.*)$/im);
  if (!match) return [];
  const rawVal = match[1].replace(/\r?\n$/, "").trim();
  const expanded = rawVal.replace(/%([^%]+)%/g, (full, varName) => {
    const key = Object.keys(process.env).find(
      (k) => k.toLowerCase() === varName.toLowerCase()
    );
    return key ? process.env[key] : full;
  });
  return expanded
    .split(";")
    .map((s) => s.trim())
    .filter(Boolean);
}

export const fileExistsBlock = {
  name: "file_exists",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (typeof params.path !== "string" || !params.path.trim()) {
      errors.push("path 必须为非空字符串");
    }
    if (
      params.glob !== undefined &&
      (typeof params.glob !== "string" || !params.glob.trim())
    ) {
      errors.push("glob 必须为非空字符串");
    }
    if (params.expectSymlink !== undefined && typeof params.expectSymlink !== "boolean") {
      errors.push("expectSymlink 必须为布尔值");
    }
    if (
      params.expectMode !== undefined &&
      (typeof params.expectMode !== "string" || !/^0?[0-7]{3}$/.test(params.expectMode.trim()))
    ) {
      errors.push("expectMode 必须为八进制权限字符串（如 \"0644\"）");
    }
    if (params.contains !== undefined) {
      if (!Array.isArray(params.contains) || params.contains.some((s) => typeof s !== "string" || !s)) {
        errors.push("contains 必须为非空字符串数组");
      }
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    if (typeof params.glob === "string" && params.glob.trim()) {
      try {
        const entries = fs.readdirSync(targetPath);
        const re = escapeGlobToRegex(params.glob.trim());
        const matched = entries.filter((name) => re.test(name));
        if (matched.length === 0) {
          return {
            ok: false,
            detail: `目录 ${targetPath} 下未找到匹配 ${params.glob} 的文件`,
          };
        }
        return {
          ok: true,
          detail: `目录 ${targetPath} 命中 ${matched.length} 个匹配文件: ${matched[0]}`,
        };
      } catch (err) {
        return {
          ok: false,
          detail: `扫描目录 ${targetPath} 失败: ${err?.message || String(err)}`,
        };
      }
    }
    let lstat;
    let stat;
    try {
      lstat = fs.lstatSync(targetPath);
      stat = fs.statSync(targetPath);
    } catch {
      return { ok: false, detail: `预期路径不存在: ${targetPath}` };
    }
    if (params.expectSymlink !== undefined) {
      const actualIsSymlink = lstat.isSymbolicLink();
      if (actualIsSymlink !== params.expectSymlink) {
        return {
          ok: false,
          detail: `路径 ${targetPath} 符号链接状态不符（期望 ${params.expectSymlink}，实际 ${actualIsSymlink}）`,
        };
      }
    }
    if (params.expectMode !== undefined && !ctx.isWindows) {
      const expectedMode = Number.parseInt(params.expectMode.trim(), 8);
      const actualMode = stat.mode & 0o777;
      if (actualMode !== expectedMode) {
        return {
          ok: false,
          detail: `路径 ${targetPath} 权限不符（期望 0${expectedMode.toString(8)}，实际 0${actualMode.toString(8)}）`,
        };
      }
    }
    if (Array.isArray(params.contains) && params.contains.length > 0) {
      const text = fs.readFileSync(targetPath, "utf8");
      const missing = params.contains.filter((needle) => !text.includes(needle));
      if (missing.length > 0) {
        return {
          ok: false,
          detail: `路径 ${targetPath} 缺少预期内容: ${missing.join(", ")}`,
        };
      }
    }
    return { ok: true, detail: `路径存在且校验通过: ${targetPath}` };
  },
};

export const fileAbsentBlock = {
  name: "file_absent",
  phases: ["verifyAuto"],
  validate(params = {}) {
    if (typeof params.path !== "string" || !params.path.trim()) {
      return ["path 必须为非空字符串"];
    }
    return [];
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    try {
      fs.lstatSync(targetPath);
      return { ok: false, detail: `预期路径应不存在，但仍存在: ${targetPath}` };
    } catch (err) {
      if (err && err.code === "ENOENT") {
        return { ok: true, detail: `确认路径不存在: ${targetPath}` };
      }
      throw err;
    }
  },
};

export const fileNotExecutableBlock = {
  name: "file_not_executable",
  phases: ["verifyAuto"],
  validate(params = {}) {
    if (typeof params.path !== "string" || !params.path.trim()) {
      return ["path 必须为非空字符串"];
    }
    return [];
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    let stat;
    try {
      stat = fs.lstatSync(targetPath);
    } catch (err) {
      if (err && err.code === "ENOENT") {
        return { ok: true, detail: `路径不存在（不可执行）: ${targetPath}` };
      }
      throw err;
    }

    if (stat.isDirectory()) {
      return { ok: true, detail: `目标是目录（不可执行）: ${targetPath}` };
    }

    if (ctx.isWindows) {
      const ext = path.extname(targetPath).toLowerCase();
      if (!WINDOWS_EXEC_EXTS.has(ext)) {
        return {
          ok: true,
          detail: `Windows 非可执行扩展名 (${ext || "<none>"}): ${targetPath}`,
        };
      }
      return {
        ok: false,
        detail: `Windows 文件具备可执行扩展名 (${ext}): ${targetPath}`,
      };
    }

    if ((stat.mode & 0o111) === 0) {
      return {
        ok: true,
        detail: `文件无执行权限位 (0o${(stat.mode & 0o777).toString(8)}): ${targetPath}`,
      };
    }
    return {
      ok: false,
      detail: `文件仍具备执行权限位 (0o${(stat.mode & 0o777).toString(8)}): ${targetPath}`,
    };
  },
};

export const jsonKeysAbsentBlock = {
  name: "json_keys_absent",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (typeof params.path !== "string" || !params.path.trim()) {
      errors.push("path 必须为非空字符串");
    }
    if (
      !Array.isArray(params.keys) ||
      params.keys.length === 0 ||
      params.keys.some((k) => typeof k !== "string" || !k.trim())
    ) {
      errors.push("keys 必须为非空字符串数组");
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    let doc;
    try {
      doc = readJsonFile(targetPath);
    } catch (err) {
      return {
        ok: false,
        detail: `读取或解析 JSON 失败 (${targetPath}): ${err?.message || String(err)}`,
      };
    }

    const found = [];
    for (const key of params.keys) {
      if (resolveDotPath(doc, key).found) {
        found.push(key);
      }
    }

    if (found.length > 0) {
      return {
        ok: false,
        detail: `${targetPath} 仍残留禁止键: ${found.join(", ")}`,
      };
    }
    return {
      ok: true,
      detail: `${targetPath} 已确认不含 ${params.keys.length} 个禁止键`,
    };
  },
};

export const jsonKeysPresentBlock = {
  name: "json_keys_present",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (typeof params.path !== "string" || !params.path.trim()) {
      errors.push("path 必须为非空字符串");
    }
    if (
      !Array.isArray(params.keys) ||
      params.keys.some((k) => typeof k !== "string" || !k.trim())
    ) {
      errors.push("keys 必须为字符串数组");
    }
    if (params.equals !== undefined && !isPlainObject(params.equals)) {
      errors.push("equals 必须为键值对对象");
    }
    if (
      Array.isArray(params.keys) &&
      params.keys.length === 0 &&
      (!isPlainObject(params.equals) || Object.keys(params.equals).length === 0)
    ) {
      errors.push("keys 与 equals 至少需提供一项断言");
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    let doc;
    try {
      doc = readJsonFile(targetPath);
    } catch (err) {
      return {
        ok: false,
        detail: `读取或解析 JSON 失败 (${targetPath}): ${err?.message || String(err)}`,
      };
    }

    const failures = [];
    for (const key of params.keys) {
      if (!resolveDotPath(doc, key).found) {
        failures.push(`缺少键 ${key}`);
      }
    }

    if (params.equals) {
      for (const [key, expected] of Object.entries(params.equals)) {
        const res = resolveDotPath(doc, key);
        if (!res.found) {
          failures.push(`缺少键 ${key}`);
        } else if (!isDeepStrictEqual(res.value, expected)) {
          failures.push(
            `键 ${key} 值不匹配: 预期 ${JSON.stringify(expected)}，实际 ${JSON.stringify(res.value)}`
          );
        }
      }
    }

    if (failures.length > 0) {
      return { ok: false, detail: `${targetPath}: ${failures.join("；")}` };
    }
    return {
      ok: true,
      detail: `${targetPath} 必需键与预期值全部校验通过`,
    };
  },
};

export const tomlAssertBlock = {
  name: "toml_assert",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (typeof params.path !== "string" || !params.path.trim()) {
      errors.push("path 必须为非空字符串");
    }
    if (params.absentTopKeys !== undefined) {
      if (
        !Array.isArray(params.absentTopKeys) ||
        params.absentTopKeys.some((k) => typeof k !== "string" || !k.trim())
      ) {
        errors.push("absentTopKeys 必须为字符串数组");
      }
    }
    if (params.absentKeys !== undefined) {
      if (
        !Array.isArray(params.absentKeys) ||
        params.absentKeys.some((k) => typeof k !== "string" || !k.trim())
      ) {
        errors.push("absentKeys 必须为字符串数组");
      }
    }
    if (params.presentKeys !== undefined) {
      if (
        !Array.isArray(params.presentKeys) ||
        params.presentKeys.some((k) => typeof k !== "string" || !k.trim())
      ) {
        errors.push("presentKeys 必须为字符串数组");
      }
    }
    if (params.equals !== undefined && !isPlainObject(params.equals)) {
      errors.push("equals 必须为键值对对象");
    }
    const hasAny =
      (Array.isArray(params.absentTopKeys) && params.absentTopKeys.length > 0) ||
      (Array.isArray(params.absentKeys) && params.absentKeys.length > 0) ||
      (Array.isArray(params.presentKeys) && params.presentKeys.length > 0) ||
      (isPlainObject(params.equals) && Object.keys(params.equals).length > 0);
    if (!hasAny) {
      errors.push("absentTopKeys / absentKeys / presentKeys / equals 至少需提供一项");
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    let raw;
    try {
      raw = fs.readFileSync(targetPath, "utf8");
    } catch (err) {
      return {
        ok: false,
        detail: `读取 TOML 文件失败 (${targetPath}): ${err?.message || String(err)}`,
      };
    }

    const { topKeys, allKeys } = parseSimpleToml(raw);
    const failures = [];

    for (const key of params.absentTopKeys || []) {
      if (topKeys.has(key)) {
        failures.push(`顶层仍存在禁止键 ${key}`);
      }
    }

    for (const key of params.absentKeys || []) {
      const prefix = `${key}.`;
      const hit =
        allKeys.has(key) ||
        Array.from(allKeys.keys()).some((existing) => existing.startsWith(prefix)) ||
        raw.includes(`[${key}]`);
      if (hit) {
        failures.push(`仍存在禁止的嵌套键或表段 ${key}`);
      }
    }

    for (const key of params.presentKeys || []) {
      if (!allKeys.has(key)) {
        failures.push(`缺少 TOML 键 ${key}`);
      }
    }

    if (params.equals) {
      for (const [key, expected] of Object.entries(params.equals)) {
        if (!allKeys.has(key)) {
          failures.push(`缺少 TOML 键 ${key}`);
        } else if (!isDeepStrictEqual(allKeys.get(key), expected)) {
          failures.push(
            `TOML 键 ${key} 值不匹配: 预期 ${JSON.stringify(expected)}，实际 ${JSON.stringify(allKeys.get(key))}`
          );
        }
      }
    }

    if (failures.length > 0) {
      return { ok: false, detail: `${targetPath}: ${failures.join("；")}` };
    }
    return { ok: true, detail: `${targetPath} TOML 断言全部通过` };
  },
};

export const ccswitchDbAssertBlock = {
  name: "ccswitch_db_assert",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (typeof params.appType !== "string" || !params.appType.trim()) {
      errors.push("appType 必须为非空字符串");
    }
    if (typeof params.expectCurrentId !== "string" || !params.expectCurrentId.trim()) {
      errors.push("expectCurrentId 必须为非空字符串");
    }
    if (params.expectPreservedIds !== undefined) {
      if (
        !Array.isArray(params.expectPreservedIds) ||
        params.expectPreservedIds.some((id) => typeof id !== "string" || !id.trim())
      ) {
        errors.push("expectPreservedIds 必须为非空字符串数组");
      }
    }
    if (params.expectAbsentIds !== undefined) {
      if (
        !Array.isArray(params.expectAbsentIds) ||
        params.expectAbsentIds.some((id) => typeof id !== "string" || !id.trim())
      ) {
        errors.push("expectAbsentIds 必须为非空字符串数组");
      }
    }
    if (
      params.expectProxyDisabled !== undefined &&
      typeof params.expectProxyDisabled !== "boolean"
    ) {
      errors.push("expectProxyDisabled 必须为布尔值");
    }
    if (
      params.checkSettingsJsonPointer !== undefined &&
      typeof params.checkSettingsJsonPointer !== "boolean"
    ) {
      errors.push("checkSettingsJsonPointer 必须为布尔值");
    }
    return errors;
  },
  async run(ctx, params) {
    const dbPath = resolvePathTemplate("~/.cc-switch/cc-switch.db", ctx);
    if (!fs.existsSync(dbPath)) {
      return { ok: false, detail: `CC Switch 数据库不存在: ${dbPath}` };
    }

    const failures = [];
    const rows = await sqliteQueryAll(
      dbPath,
      "SELECT id, is_current FROM providers WHERE app_type = ?",
      [params.appType]
    );

    const currentRows = rows.filter((r) => Number(r.is_current) === 1);
    if (currentRows.length !== 1 || currentRows[0].id !== params.expectCurrentId) {
      failures.push(
        `app_type=${params.appType} 当前激活供应商应唯一为 "${params.expectCurrentId}"，实际为 [${currentRows.map((r) => r.id).join(", ")}]`
      );
    }

    const rowById = new Map(rows.map((r) => [r.id, r]));
    for (const preservedId of params.expectPreservedIds || []) {
      const row = rowById.get(preservedId);
      if (!row) {
        failures.push(`预期保留的旧供应商 "${preservedId}" 不存在`);
      } else if (Number(row.is_current) !== 0) {
        failures.push(`旧供应商 "${preservedId}" 应为 is_current=0，实际为 ${row.is_current}`);
      }
    }
    for (const absentId of params.expectAbsentIds || []) {
      if (rowById.has(absentId)) {
        failures.push(`预期已清理的历史重复供应商 "${absentId}" 仍存在于数据库`);
      }
    }

    if (params.expectProxyDisabled) {
      const tables = await sqliteQueryAll(
        dbPath,
        "SELECT name FROM sqlite_master WHERE type='table' AND name='proxy_config'"
      );
      if (tables.length > 0) {
        const proxyRows = await sqliteQueryAll(dbPath, "SELECT * FROM proxy_config");
        for (const row of proxyRows) {
          for (const [col, val] of Object.entries(row)) {
            if (
              (col === "enabled" || col.endsWith("_enabled")) &&
              Number(val) !== 0
            ) {
              failures.push(`proxy_config.${col} 未复位为 0 (实际=${val})`);
            }
          }
        }
      }
    }

    if (params.checkSettingsJsonPointer) {
      const settingsPath = resolvePathTemplate("~/.cc-switch/settings.json", ctx);
      const pointerKey = APP_TYPE_TO_POINTER_KEY[params.appType.toLowerCase()];
      if (!pointerKey) {
        failures.push(`未知的 appType 指针映射: ${params.appType}`);
      } else if (!fs.existsSync(settingsPath)) {
        failures.push(`缺少 ~/.cc-switch/settings.json，无法校验 ${pointerKey}`);
      } else {
        try {
          const settingsDoc = readJsonFile(settingsPath);
          if (settingsDoc[pointerKey] !== params.expectCurrentId) {
            failures.push(
              `settings.json.${pointerKey} 应为 "${params.expectCurrentId}"，实际为 ${JSON.stringify(settingsDoc[pointerKey])}`
            );
          }
        } catch (err) {
          failures.push(`解析 ${settingsPath} 失败: ${err?.message || String(err)}`);
        }
      }
    }

    if (failures.length > 0) {
      return { ok: false, detail: failures.join("；") };
    }

    return {
      ok: true,
      detail: `CC Switch DB (${params.appType}) 校验通过: current=${params.expectCurrentId}`,
    };
  },
};

export const cliVersionOkBlock = {
  name: "cli_version_ok",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (typeof params.binary !== "string" || !params.binary.trim()) {
      errors.push("binary 必须为非空字符串");
    }
    if (
      params.expectContains !== undefined &&
      typeof params.expectContains !== "string"
    ) {
      errors.push("expectContains 必须为字符串");
    }
    return errors;
  },
  async run(ctx, params) {
    const rawBinary = params.binary.trim();
    const isBareName =
      !rawBinary.includes("/") &&
      !rawBinary.includes("\\") &&
      !rawBinary.startsWith("~") &&
      !rawBinary.startsWith("$");

    let binaryPath;
    if (isBareName) {
      const hasExt =
        ctx.isWindows && WINDOWS_EXEC_EXTS.has(path.extname(rawBinary).toLowerCase());
      const candidates = ctx.isWindows
        ? hasExt
          ? [rawBinary]
          : [`${rawBinary}.exe`, `${rawBinary}.cmd`, `${rawBinary}.bat`, rawBinary]
        : [rawBinary];
      const lowerBare = rawBinary.toLowerCase().replace(/\.exe$/i, "");
      const primaryDir =
        lowerBare === "codex" && ctx.codexBinDir
          ? ctx.codexBinDir
          : lowerBare === "grok"
            ? path.join(ctx.homeDir, ".grok", "bin")
            : ctx.managedBinDir;
      const searchDirs =
        primaryDir === ctx.managedBinDir ? [ctx.managedBinDir] : [primaryDir, ctx.managedBinDir];
      binaryPath =
        searchDirs
          .flatMap((dir) => candidates.map((c) => path.join(dir, c)))
          .find((p) => fs.existsSync(p)) ||
        path.join(primaryDir, candidates[0]);
    } else {
      binaryPath = resolvePathTemplate(rawBinary, ctx);
    }
    if (!fs.existsSync(binaryPath)) {
      return { ok: false, detail: `CLI 可执行文件不存在: ${binaryPath}` };
    }

    const useShell = ctx.isWindows && /\.(cmd|bat)$/i.test(binaryPath);
    const res = spawnSync(binaryPath, ["--version"], {
      encoding: "utf8",
      timeout: 60_000,
      env: {
        ...process.env,
        ...ctx.childEnv,
        DISABLE_AUTOUPDATER: "1",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        AGY_CLI_DISABLE_AUTO_UPDATE: "true",
        GROK_STORAGE_MODE: "local",
      },
      shell: useShell,
      windowsHide: true,
    });

    if (res.error) {
      return {
        ok: false,
        detail: `启动 ${binaryPath} --version 失败: ${res.error.message}`,
      };
    }

    const combined = `${res.stdout || ""}\n${res.stderr || ""}`.trim();
    if (res.status !== 0) {
      return {
        ok: false,
        detail: `${binaryPath} --version 退出码非 0 (${res.status}): ${combined.slice(0, 200)}`,
      };
    }

    if (params.expectContains && !combined.includes(params.expectContains)) {
      return {
        ok: false,
        detail: `${binaryPath} --version 输出未包含 "${params.expectContains}"，实际输出: ${combined.slice(0, 200)}`,
      };
    }

    return {
      ok: true,
      detail: `${binaryPath} --version 正常: ${combined.split(/\r?\n/)[0] || "(empty)"}`,
    };
  },
};

export const pathPrecedenceOkBlock = {
  name: "path_precedence_ok",
  phases: ["verifyAuto"],
  validate(params = {}) {
    if (typeof params.binaryName !== "string" || !params.binaryName.trim()) {
      return ["binaryName 必须为非空字符串"];
    }
    return [];
  },
  async run(ctx, params) {
    const delimiter = ctx.isWindows ? ";" : ":";
    const managedNorm = ctx.isWindows
      ? path.resolve(ctx.managedBinDir).toLowerCase()
      : path.resolve(ctx.managedBinDir);

    const rawChildPath = ctx.childEnv?.PATH ?? ctx.childEnv?.Path ?? "";
    const childPathDirs = rawChildPath
      ? rawChildPath.split(delimiter).map((s) => s.trim()).filter(Boolean)
      : [];
    const childHasManaged = childPathDirs.some((d) => {
      const n = ctx.isWindows ? path.resolve(d).toLowerCase() : path.resolve(d);
      return n === managedNorm;
    });

    const searchDirs = [];
    const pushUnique = (dir) => {
      if (!dir) return;
      const key = ctx.isWindows ? path.resolve(dir).toLowerCase() : path.resolve(dir);
      if (!searchDirs.some((x) => (ctx.isWindows ? path.resolve(x).toLowerCase() : path.resolve(x)) === key)) {
        searchDirs.push(dir);
      }
    };

    if (childHasManaged) {
      // Explicit PATH already includes managedBinDir; preserve its exact precedence order
      for (const d of childPathDirs) pushUnique(d);
      for (const d of ctx.prependPathDirs || []) pushUnique(d);
    } else {
      // Evaluate persisted host PATH order written by the installer (HKCU\Environment\Path on Windows,
      // login shell profiles on Unix) without artificially prepending managedBinDir ahead of shadow dirs.
      if (ctx.isWindows) {
        for (const d of readWindowsRegistryPathDirs(ctx)) pushUnique(d);
      } else {
        for (const d of evaluateUnixShellPathDirs(ctx)) pushUnique(d);
      }
      const persistedShadows = new Set(
        (ctx.persistedShadowDirs || []).map((d) =>
          ctx.isWindows ? path.resolve(d).toLowerCase() : path.resolve(d)
        )
      );
      for (const d of ctx.prependPathDirs || []) {
        const norm = ctx.isWindows ? path.resolve(d).toLowerCase() : path.resolve(d);
        if (!persistedShadows.has(norm)) {
          pushUnique(d);
        }
      }
      for (const d of childPathDirs) pushUnique(d);
      const procPath = process.env.PATH || process.env.Path || "";
      for (const d of procPath.split(delimiter).map((s) => s.trim()).filter(Boolean)) {
        pushUnique(d);
      }
    }

    const firstHit = findFirstExecutableInDirs(
      searchDirs,
      params.binaryName.trim(),
      ctx.isWindows
    );
    if (!firstHit) {
      return {
        ok: false,
        detail: `PATH 中未找到可执行文件 ${params.binaryName}（受管目录: ${ctx.managedBinDir}）`,
      };
    }

    const hitDir = path.dirname(path.resolve(firstHit));
    const hitNorm = ctx.isWindows ? hitDir.toLowerCase() : hitDir;
    if (hitNorm !== managedNorm) {
      return {
        ok: false,
        detail: `${params.binaryName} 首次命中 ${firstHit}，未优先命中受管目录 ${ctx.managedBinDir}`,
      };
    }

    return {
      ok: true,
      detail: `${params.binaryName} 正确优先命中受管目录: ${firstHit}`,
    };
  },
};

export const windowsRegistryPathTypeOkBlock = {
  name: "windows_registry_path_type_ok",
  phases: ["verifyAuto"],
  platforms: ["windows"],
  validate(params = {}) {
    if (typeof params.expectContains !== "string" || !params.expectContains.trim()) {
      return ["expectContains 必须为非空字符串"];
    }
    return [];
  },
  async run(ctx, params) {
    const expectContains = resolvePathTemplate(params.expectContains, ctx);
    let stdout = "";

    if (typeof ctx.mockRegQueryOutput === "string") {
      stdout = ctx.mockRegQueryOutput;
    } else {
      const res = spawnSync(
        "reg.exe",
        ["query", "HKCU\\Environment", "/v", "Path"],
        { encoding: "utf8", windowsHide: true }
      );
      if (res.error || res.status !== 0) {
        const msg = res.error?.message || res.stderr || res.stdout || `exit=${res.status}`;
        return {
          ok: false,
          detail: `查询 Windows 注册表 HKCU\\Environment\\Path 失败: ${msg.trim()}`,
        };
      }
      stdout = res.stdout || "";
    }

    const parsed = parseWindowsRegPathQuery(stdout, expectContains);
    return { ok: parsed.ok, detail: parsed.detail };
  },
};

export const logNoSecretLeakBlock = {
  name: "log_no_secret_leak",
  phases: ["verifyAuto"],
  validate(params = {}) {
    if (params.extraSecrets !== undefined) {
      if (
        !Array.isArray(params.extraSecrets) ||
        params.extraSecrets.some((s) => typeof s !== "string" || !s.length)
      ) {
        return ["extraSecrets 必须为非空字符串数组"];
      }
    }
    return [];
  },
  async run(ctx, params = {}) {
    const logPath = resolvePathTemplate("$APP_LOG_FILE", ctx);
    if (!fs.existsSync(logPath)) {
      return {
        ok: true,
        detail: `日志文件尚不存在，无明文密钥泄露: ${logPath}`,
      };
    }

    const fullBuf = fs.readFileSync(logPath);
    const startOffset =
      Number.isInteger(ctx.logStartOffset) &&
      ctx.logStartOffset > 0 &&
      ctx.logStartOffset <= fullBuf.length
        ? ctx.logStartOffset
        : 0;
    const content = fullBuf.subarray(startOffset).toString("utf8");
    const lines = content.split(/\r?\n/);
    const leaks = [];

    const patterns = [
      { label: "sk-key", regex: /\bsk-[A-Za-z0-9_-]{12,}/g },
      { label: "bearer", regex: /\bBearer\s+[A-Za-z0-9._-]{12,}/gi },
      { label: "anthropic-env", regex: /ANTHROPIC_AUTH_TOKEN\s*=\s*sk-[A-Za-z0-9_-]+/gi },
    ];

    const extraSecrets = (params.extraSecrets || []).filter((s) => s.length > 0);

    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      const lineNo = i + 1;

      for (const { label, regex } of patterns) {
        regex.lastIndex = 0;
        let match;
        while ((match = regex.exec(line)) !== null) {
          const matched = match[0];
          if (
            matched.includes("***") ||
            matched.includes("REDACTED") ||
            matched.includes("redacted")
          ) {
            continue;
          }
          leaks.push(`L${lineNo}[${label}]:${redactSecretToken(matched)}`);
          if (leaks.length >= 10) break;
        }
        if (leaks.length >= 10) break;
      }

      for (const secret of extraSecrets) {
        if (line.includes(secret)) {
          leaks.push(`L${lineNo}[extraSecret]:${redactSecretToken(secret)}`);
          if (leaks.length >= 10) break;
        }
      }
      if (leaks.length >= 10) break;
    }

    if (leaks.length > 0) {
      return {
        ok: false,
        detail: `日志 ${logPath} 检出明文密钥泄露 (${leaks.length} 处，已脱敏): ${leaks.join(", ")}`,
      };
    }

    return {
      ok: true,
      detail: `日志 ${logPath} 扫描完成 (${lines.length} 行)，零明文密钥泄露`,
    };
  },
};

export const logContainsBlock = {
  name: "log_contains",
  phases: ["verifyAuto"],
  validate(params = {}) {
    if (
      !Array.isArray(params.patterns) ||
      params.patterns.length === 0 ||
      params.patterns.some((p) => typeof p !== "string" || !p.length)
    ) {
      return ["patterns 必须为非空字符串数组"];
    }
    return [];
  },
  async run(ctx, params) {
    const logPath = resolvePathTemplate("$APP_LOG_FILE", ctx);
    if (!fs.existsSync(logPath)) {
      return { ok: false, detail: `日志文件不存在: ${logPath}` };
    }

    const fullBuf = fs.readFileSync(logPath);
    const startOffset =
      Number.isInteger(ctx.logStartOffset) &&
      ctx.logStartOffset > 0 &&
      ctx.logStartOffset <= fullBuf.length
        ? ctx.logStartOffset
        : 0;
    const content = fullBuf.subarray(startOffset).toString("utf8");
    const missing = [];

    for (const pat of params.patterns) {
      let matched = false;
      if (pat.startsWith("/") && pat.lastIndexOf("/") > 0) {
        const lastSlash = pat.lastIndexOf("/");
        const body = pat.slice(1, lastSlash);
        const flags = pat.slice(lastSlash + 1);
        try {
          const re = new RegExp(body, flags);
          matched = re.test(content);
        } catch {
          matched = content.includes(pat);
        }
      } else {
        matched = content.includes(pat);
      }
      if (!matched) {
        missing.push(pat);
      }
    }

    if (missing.length > 0) {
      return {
        ok: false,
        detail: `日志 ${logPath} 缺少预期关键字: ${missing.join(", ")}`,
      };
    }

    return {
      ok: true,
      detail: `日志 ${logPath} 已命中全部 ${params.patterns.length} 个预期关键字`,
    };
  },
};

export const autorunResultAssertBlock = {
  name: "autorun_result_assert",
  phases: ["verifyAuto"],
  validate(params = {}) {
    const errors = [];
    if (
      params.expectReady !== undefined &&
      typeof params.expectReady !== "boolean"
    ) {
      errors.push("expectReady 必须为布尔值");
    }
    if (
      params.expectOutcome !== undefined &&
      params.expectOutcome !== "ready" &&
      params.expectOutcome !== "failed"
    ) {
      errors.push('expectOutcome 必须为 "ready" 或 "failed"');
    }
    if (
      params.expectAction !== undefined &&
      (typeof params.expectAction !== "string" || !params.expectAction.trim())
    ) {
      errors.push("expectAction 必须为非空字符串");
    }
    if (params.expectComponents !== undefined) {
      if (!isPlainObject(params.expectComponents)) {
        errors.push("expectComponents 必须为组件状态映射对象");
      } else {
        for (const [k, v] of Object.entries(params.expectComponents)) {
          if (typeof v !== "string" || !v.trim()) {
            errors.push(`expectComponents.${k} 必须为非空字符串`);
          }
        }
      }
    }
    if (
      params.expectMinProbes !== undefined &&
      (!Number.isInteger(params.expectMinProbes) || params.expectMinProbes < 0)
    ) {
      errors.push("expectMinProbes 必须为非负整数");
    }
    if (
      params.expectMaxProbes !== undefined &&
      (!Number.isInteger(params.expectMaxProbes) || params.expectMaxProbes < 0)
    ) {
      errors.push("expectMaxProbes 必须为非负整数");
    }
    if (
      params.expectRepairOk !== undefined &&
      typeof params.expectRepairOk !== "boolean"
    ) {
      errors.push("expectRepairOk 必须为布尔值");
    }
    if (
      params.expectHasUpdate !== undefined &&
      typeof params.expectHasUpdate !== "boolean"
    ) {
      errors.push("expectHasUpdate 必须为布尔值");
    }
    if (
      params.expectLatestVersion !== undefined &&
      (typeof params.expectLatestVersion !== "string" ||
        !params.expectLatestVersion.trim())
    ) {
      errors.push("expectLatestVersion 必须为非空字符串");
    }
    if (
      params.expectFeedbackReceiptUuid !== undefined &&
      typeof params.expectFeedbackReceiptUuid !== "boolean"
    ) {
      errors.push("expectFeedbackReceiptUuid 必须为布尔值");
    }
    if (params.expectErrorContains !== undefined) {
      if (
        !Array.isArray(params.expectErrorContains) ||
        params.expectErrorContains.length === 0 ||
        params.expectErrorContains.some((s) => typeof s !== "string" || !s.length)
      ) {
        errors.push("expectErrorContains 必须为非空字符串数组");
      }
    }
    return errors;
  },
  async run(ctx, params = {}) {
    if (!ctx.autorunResultPath) {
      return {
        ok: false,
        detail: "ctx.autorunResultPath 未配置，无法校验自动验收结果",
      };
    }
    if (!fs.existsSync(ctx.autorunResultPath)) {
      return {
        ok: false,
        detail: `自动验收结果文件不存在: ${ctx.autorunResultPath}`,
      };
    }

    let doc;
    try {
      doc = readJsonFile(ctx.autorunResultPath);
    } catch (err) {
      return {
        ok: false,
        detail: `解析自动验收结果 JSON 失败: ${err?.message || String(err)}`,
      };
    }

    const failures = [];
    const actualReady = Boolean(doc.ready);

    if (params.expectReady !== undefined && actualReady !== params.expectReady) {
      failures.push(`ready 应为 ${params.expectReady}，实际为 ${actualReady}`);
    }

    const rows = Array.isArray(doc.rows) ? doc.rows : [];
    const describeRowDiag = (row) => {
      if (!row || typeof row !== "object") return "";
      const bits = [];
      if (typeof row.detail === "string" && row.detail.trim()) {
        bits.push(`detail=${row.detail.trim().slice(0, 180)}`);
      }
      const failedGates = Array.isArray(row.gates)
        ? row.gates.filter((g) => g && g.ok === false)
        : [];
      if (failedGates.length > 0) {
        bits.push(
          `failedGates=[${failedGates
            .map((g) => `${g.gate}:${g.code || ""}:${String(g.message || "").slice(0, 120)}`)
            .join("; ")}]`
        );
      }
      const probes = row.modelProbes ?? row.model_probes;
      const failedProbes = Array.isArray(probes)
        ? probes.filter((p) => p && p.ok === false)
        : [];
      if (failedProbes.length > 0) {
        bits.push(
          `failedProbes=[${failedProbes
            .map((p) => `${p.model}:${String(p.error || "fail").slice(0, 120)}`)
            .join("; ")}]`
        );
      }
      return bits.length > 0 ? ` (${bits.join(" | ")})` : "";
    };

    if (params.expectOutcome !== undefined) {
      const actualOutcome =
        typeof doc.outcome === "string"
          ? doc.outcome
          : actualReady
            ? "ready"
            : "failed";
      if (actualOutcome !== params.expectOutcome) {
        const diagBits = [];
        const nonReady = rows.filter(
          (r) => r && r.status !== "ready" && r.status !== "skipped"
        );
        if (nonReady.length > 0) {
          diagBits.push(
            `nonReady=[${nonReady
              .map((r) => `${r.id}:${r.status}${describeRowDiag(r)}`)
              .join("; ")}]`
          );
        }
        const aiTasks = Array.isArray(doc.aiTasks) ? doc.aiTasks : [];
        const failedTasks = aiTasks.filter((t) => t && t.outcome !== "success");
        if (failedTasks.length > 0) {
          diagBits.push(
            `aiTasks=[${failedTasks
              .slice(0, 3)
              .map(
                (t) =>
                  `${t.component}/${t.stage}:${String(t.deterministicError || t.summary || "").slice(0, 220)}`
              )
              .join("; ")}]`
          );
        }
        if (typeof doc.error === "string" && doc.error.trim()) {
          diagBits.push(`error=${doc.error.trim().slice(0, 200)}`);
        }
        const suffix = diagBits.length > 0 ? ` | ${diagBits.join(" | ")}` : "";
        failures.push(
          `outcome 应为 ${params.expectOutcome}，实际为 ${actualOutcome}${suffix}`
        );
      }
    }

    if (params.expectAction !== undefined) {
      const actualAction = typeof doc.action === "string" ? doc.action : "";
      if (actualAction !== params.expectAction) {
        failures.push(
          `action 应为 "${params.expectAction}"，实际为 "${actualAction || "<missing>"}"`
        );
      }
    }


    if (params.expectComponents) {
      const rowMap = new Map(rows.map((r) => [r.id, r]));
      for (const [compId, expectedStatus] of Object.entries(
        params.expectComponents
      )) {
        const row = rowMap.get(compId);
        const actualStatus = row?.status;
        if (actualStatus !== expectedStatus) {
          failures.push(
            `组件 ${compId} 状态应为 ${expectedStatus}，实际为 ${actualStatus ?? "<missing>"}${describeRowDiag(row)}`
          );
        }
      }
    }

    if (params.expectMinProbes !== undefined || params.expectMaxProbes !== undefined) {
      let totalProbes = 0;
      for (const row of rows) {
        const probes = row.modelProbes ?? row.model_probes;
        if (Array.isArray(probes)) {
          totalProbes += probes.length;
        }
      }
      if (totalProbes === 0 && typeof doc.probeCount === "number") {
        totalProbes = doc.probeCount;
      }
      if (params.expectMinProbes !== undefined && totalProbes < params.expectMinProbes) {
        failures.push(
          `模型探针数量 ${totalProbes} 低于预期下限 ${params.expectMinProbes}`
        );
      }
      if (params.expectMaxProbes !== undefined && totalProbes > params.expectMaxProbes) {
        failures.push(
          `模型探针数量 ${totalProbes} 高于预期上限 ${params.expectMaxProbes}`
        );
      }
    }

    if (params.expectRepairOk !== undefined) {
      const actualRepairOk = doc.repairResult?.ok;
      if (actualRepairOk !== params.expectRepairOk) {
        failures.push(
          `repairResult.ok 应为 ${params.expectRepairOk}，实际为 ${JSON.stringify(actualRepairOk)}${doc.repairResult?.error ? ` (${String(doc.repairResult.error).slice(0, 160)})` : ""}`
        );
      }
    }

    if (params.expectHasUpdate !== undefined) {
      const actualHasUpdate = doc.updateInfo?.hasUpdate;
      if (actualHasUpdate !== params.expectHasUpdate) {
        failures.push(
          `updateInfo.hasUpdate 应为 ${params.expectHasUpdate}，实际为 ${JSON.stringify(actualHasUpdate)}`
        );
      }
    }

    if (params.expectLatestVersion !== undefined) {
      const actualLatest = doc.updateInfo?.latestVersion;
      if (actualLatest !== params.expectLatestVersion) {
        failures.push(
          `updateInfo.latestVersion 应为 "${params.expectLatestVersion}"，实际为 ${JSON.stringify(actualLatest)}`
        );
      }
    }

    if (params.expectFeedbackReceiptUuid === true) {
      const receipt = typeof doc.feedbackReceiptId === "string" ? doc.feedbackReceiptId : "";
      if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(receipt)) {
        failures.push(
          `feedbackReceiptId 应为 36 位 UUID，实际为 ${JSON.stringify(doc.feedbackReceiptId ?? null)}`
        );
      }
    }

    if (Array.isArray(params.expectErrorContains) && params.expectErrorContains.length > 0) {
      const errStr = typeof doc.error === "string" ? doc.error : "";
      const missing = params.expectErrorContains.filter((needle) => !errStr.includes(needle));
      if (missing.length > 0) {
        failures.push(
          `error 缺少预期关键字 [${missing.join(", ")}]，实际为 ${JSON.stringify(errStr || null)}`
        );
      }
    }

    if (failures.length > 0) {
      const errNote =
        typeof doc.error === "string" && doc.error.trim()
          ? `；autorunError=${doc.error.trim().slice(0, 220)}`
          : "";
      return {
        ok: false,
        detail: `自动验收结果断言失败 (${ctx.autorunResultPath}): ${failures.join("；")}${errNote}`,
      };
    }

    return {
      ok: true,
      detail: `自动验收结果断言通过 (ready=${actualReady}, rows=${rows.length})`,
    };
  },
};

export const verifyAutoBlocks = [
  fileExistsBlock,
  fileAbsentBlock,
  fileNotExecutableBlock,
  jsonKeysAbsentBlock,
  jsonKeysPresentBlock,
  tomlAssertBlock,
  ccswitchDbAssertBlock,
  cliVersionOkBlock,
  pathPrecedenceOkBlock,
  windowsRegistryPathTypeOkBlock,
  logNoSecretLeakBlock,
  logContainsBlock,
  autorunResultAssertBlock,
];
