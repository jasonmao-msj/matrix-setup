import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { resolvePathTemplate } from "./paths.mjs";
import { sqliteExec } from "./sqlite-helper.mjs";

const CCSWITCH_SCHEMA_SQL = `
CREATE TABLE IF NOT EXISTS providers (
  id TEXT NOT NULL,
  app_type TEXT NOT NULL,
  name TEXT NOT NULL,
  settings_config TEXT NOT NULL,
  website_url TEXT,
  category TEXT,
  created_at INTEGER,
  sort_index INTEGER,
  notes TEXT,
  icon TEXT,
  icon_color TEXT,
  meta TEXT NOT NULL DEFAULT '{}',
  is_current BOOLEAN NOT NULL DEFAULT 0,
  in_failover_queue BOOLEAN NOT NULL DEFAULT 0,
  PRIMARY KEY (id, app_type)
);
CREATE TABLE IF NOT EXISTS provider_endpoints (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  provider_id TEXT NOT NULL,
  app_type TEXT NOT NULL,
  url TEXT NOT NULL,
  added_at INTEGER
);
CREATE TABLE IF NOT EXISTS proxy_config (
  id INTEGER PRIMARY KEY,
  enabled BOOLEAN NOT NULL DEFAULT 0
);
`;

const APP_TYPE_TO_POINTER_KEY = {
  claude: "currentProviderClaude",
  codex: "currentProviderCodex",
  agy: "currentProviderAgy",
};

function isPlainObject(val) {
  return typeof val === "object" && val !== null && !Array.isArray(val);
}

function sqlQuote(str) {
  return `'${String(str).replaceAll("'", "''")}'`;
}

function readJsonObjectOrEmpty(filePath) {
  try {
    const raw = fs.readFileSync(filePath, "utf8").replace(/^\uFEFF/, "");
    const parsed = JSON.parse(raw);
    return isPlainObject(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

export const seedCcswitchDbBlock = {
  name: "seed_ccswitch_db",
  phases: ["setup"],
  validate(params = {}) {
    const errors = [];
    if (params.legacyProvider !== undefined) {
      if (!isPlainObject(params.legacyProvider)) {
        errors.push("legacyProvider 必须为对象");
      } else {
        const lp = params.legacyProvider;
        if (typeof lp.id !== "string" || !lp.id.trim()) {
          errors.push("legacyProvider.id 必须为非空字符串");
        }
        if (typeof lp.appType !== "string" || !lp.appType.trim()) {
          errors.push("legacyProvider.appType 必须为非空字符串");
        }
        if (typeof lp.name !== "string" || !lp.name.trim()) {
          errors.push("legacyProvider.name 必须为非空字符串");
        }
        if (
          lp.isCurrent !== undefined &&
          (typeof lp.isCurrent !== "number" || (lp.isCurrent !== 0 && lp.isCurrent !== 1))
        ) {
          errors.push("legacyProvider.isCurrent 必须为 0 或 1");
        }
        if (
          lp.settingsConfig !== undefined &&
          typeof lp.settingsConfig !== "string" &&
          !isPlainObject(lp.settingsConfig)
        ) {
          errors.push("legacyProvider.settingsConfig 必须为对象或 JSON 字符串");
        }
      }
    }

    if (params.proxyEnabled !== undefined && typeof params.proxyEnabled !== "boolean") {
      errors.push("proxyEnabled 必须为布尔值");
    }
    if (
      params.writeProxyPlaceholder !== undefined &&
      typeof params.writeProxyPlaceholder !== "boolean"
    ) {
      errors.push("writeProxyPlaceholder 必须为布尔值");
    }
    if (params.customConfigDirs !== undefined) {
      if (!isPlainObject(params.customConfigDirs)) {
        errors.push("customConfigDirs 必须为对象");
      } else {
        for (const key of ["claude", "codex", "agy"]) {
          const val = params.customConfigDirs[key];
          if (val !== undefined && (typeof val !== "string" || !val.trim())) {
            errors.push(`customConfigDirs.${key} 必须为非空字符串`);
          }
        }
      }
    }
    return errors;
  },
  async run(ctx, params = {}) {
    const dbPath = resolvePathTemplate("~/.cc-switch/cc-switch.db", ctx);
    const settingsPath = resolvePathTemplate("~/.cc-switch/settings.json", ctx);
    fs.mkdirSync(path.dirname(dbPath), { recursive: true });

    const sqlStatements = [CCSWITCH_SCHEMA_SQL];
    const settingsDoc = readJsonObjectOrEmpty(settingsPath);
    let settingsDirty = false;
    const notes = [];

    // 1. Custom config dirs (written to ~/.cc-switch/settings.json)
    let claudeDir = resolvePathTemplate("~/.claude", ctx);
    let codexDir = resolvePathTemplate("~/.codex", ctx);
    let agyConfigDir = resolvePathTemplate("~/.gemini/config", ctx);

    if (params.customConfigDirs) {
      const mapping = [
        ["claude", "claudeConfigDir", (p) => { claudeDir = p; }],
        ["codex", "codexConfigDir", (p) => { codexDir = p; }],
        ["agy", "agyConfigDir", (p) => { agyConfigDir = p; }],
      ];
      for (const [paramKey, settingKey, assign] of mapping) {
        const rawDir = params.customConfigDirs[paramKey];
        if (rawDir) {
          const resolved = resolvePathTemplate(rawDir, ctx);
          fs.mkdirSync(resolved, { recursive: true });
          settingsDoc[settingKey] = resolved;
          settingsDirty = true;
          assign(resolved);
          notes.push(`${settingKey}=${resolved}`);
        }
      }
    }

    // 2. Legacy provider row
    if (params.legacyProvider) {
      const lp = params.legacyProvider;
      const isCurrent = lp.isCurrent ?? 1;
      const settingsConfigStr =
        typeof lp.settingsConfig === "string"
          ? lp.settingsConfig
          : JSON.stringify(lp.settingsConfig ?? {});
      const nowSec = Math.floor(Date.now() / 1000);

      sqlStatements.push(
        `INSERT OR REPLACE INTO providers (id, app_type, name, settings_config, created_at, is_current)
         VALUES (${sqlQuote(lp.id)}, ${sqlQuote(lp.appType)}, ${sqlQuote(lp.name)}, ${sqlQuote(settingsConfigStr)}, ${nowSec}, ${isCurrent ? 1 : 0});`
      );

      const pointerKey = APP_TYPE_TO_POINTER_KEY[lp.appType.toLowerCase()];
      if (pointerKey && isCurrent) {
        settingsDoc[pointerKey] = lp.id;
        settingsDirty = true;
      }
      notes.push(`legacyProvider=${lp.appType}:${lp.id}(is_current=${isCurrent ? 1 : 0})`);
    }

    // 3. Proxy config toggle
    if (params.proxyEnabled !== undefined) {
      sqlStatements.push(
        `INSERT OR REPLACE INTO proxy_config (id, enabled) VALUES (1, ${params.proxyEnabled ? 1 : 0});`
      );
      notes.push(`proxy_config.enabled=${params.proxyEnabled ? 1 : 0}`);
    }

    await sqliteExec(dbPath, sqlStatements.join("\n"));

    if (settingsDirty) {
      fs.writeFileSync(settingsPath, `${JSON.stringify(settingsDoc, null, 2)}\n`, "utf8");
    }

    // 4. Write PROXY_MANAGED placeholders to live client configs
    if (params.writeProxyPlaceholder) {
      // Claude Code
      fs.mkdirSync(claudeDir, { recursive: true });
      const claudeSettingsPath = path.join(claudeDir, "settings.json");
      const claudeDoc = readJsonObjectOrEmpty(claudeSettingsPath);
      const claudeEnv = isPlainObject(claudeDoc.env) ? { ...claudeDoc.env } : {};
      claudeEnv.ANTHROPIC_AUTH_TOKEN = "PROXY_MANAGED";
      claudeEnv.ANTHROPIC_BASE_URL = "http://127.0.0.1:15721";
      claudeDoc.env = claudeEnv;
      fs.writeFileSync(
        claudeSettingsPath,
        `${JSON.stringify(claudeDoc, null, 2)}\n`,
        "utf8"
      );

      // Codex CLI
      fs.mkdirSync(codexDir, { recursive: true });
      const codexAuthPath = path.join(codexDir, "auth.json");
      fs.writeFileSync(
        codexAuthPath,
        `${JSON.stringify({ auth_mode: "apikey", OPENAI_API_KEY: "PROXY_MANAGED" }, null, 2)}\n`,
        "utf8"
      );
      const codexConfigPath = path.join(codexDir, "config.toml");
      fs.writeFileSync(
        codexConfigPath,
        [
          'model_provider = "proxy_managed"',
          "",
          "[model_providers.proxy_managed]",
          'name = "PROXY_MANAGED"',
          'base_url = "http://127.0.0.1:15721/v1"',
          'wire_api = "responses"',
          "",
        ].join("\n"),
        "utf8"
      );

      // Antigravity CLI
      fs.mkdirSync(agyConfigDir, { recursive: true });
      const agyConfigPath = path.join(agyConfigDir, "config.json");
      const agyDoc = readJsonObjectOrEmpty(agyConfigPath);
      agyDoc.gateway = {
        ...(isPlainObject(agyDoc.gateway) ? agyDoc.gateway : {}),
        enabled: true,
        url: "http://127.0.0.1:15721",
        apiKey: "PROXY_MANAGED",
      };
      fs.writeFileSync(
        agyConfigPath,
        `${JSON.stringify(agyDoc, null, 2)}\n`,
        "utf8"
      );

      notes.push("已写入三端 PROXY_MANAGED 占位配置");
    }

    return {
      ok: true,
      detail: `已初始化 CC Switch 数据库 ${dbPath}${notes.length ? ` (${notes.join("；")})` : ""}`,
    };
  },
};

export const lockRunningExeBlock = {
  name: "lock_running_exe",
  phases: ["setup"],
  platforms: ["windows"],
  validate(params = {}) {
    if (typeof params.path !== "string" || !params.path.trim()) {
      return ["path 必须为非空字符串"];
    }
    return [];
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    fs.mkdirSync(path.dirname(targetPath), { recursive: true });

    if (!fs.existsSync(targetPath)) {
      // 严禁复制 node.exe：node.exe --version 输出 v22.x.x 会被 evaluate_cli_reuse 误判为已满足最低版本而跳过覆盖安装。
      // 写入非 PE 占位字节并用系统文件句柄锁定：既确保版本探测判定 NeedsInstall，又在原子落盘时真实触发 Windows .old.<ts>.exe 热替换。
      fs.writeFileSync(targetPath, "TM_REAL_DEVICE_LOCKED_STALE_EXE_PLACEHOLDER\n", "utf8");
    }

    const psScript = [
      "$f = [System.IO.File]::Open($env:TM_LOCK_TARGET, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read);",
      "[Console]::Out.WriteLine('LOCKED');",
      "[Console]::Out.Flush();",
      "Start-Sleep -Seconds 600;",
      "$f.Close();",
    ].join(" ");

    const child = spawn(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-Command", psScript],
      {
        env: { ...process.env, TM_LOCK_TARGET: targetPath },
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      }
    );

    await new Promise((resolve, reject) => {
      let stdoutBuf = "";
      let stderrBuf = "";
      const timer = setTimeout(() => {
        cleanupListeners();
        resolve();
      }, 4000);
      timer.unref();

      function cleanupListeners() {
        clearTimeout(timer);
        child.stdout?.off("data", onData);
        child.stderr?.off("data", onErrData);
        child.off("error", onError);
        child.off("exit", onExit);
      }
      function onData(chunk) {
        stdoutBuf += chunk.toString("utf8");
        if (stdoutBuf.includes("LOCKED")) {
          cleanupListeners();
          resolve();
        }
      }
      function onErrData(chunk) {
        stderrBuf += chunk.toString("utf8");
      }
      function onError(err) {
        cleanupListeners();
        reject(err);
      }
      function onExit(code) {
        cleanupListeners();
        reject(new Error(`文件锁子进程提前退出 (code=${code}): ${stderrBuf.trim()}`));
      }

      child.stdout?.on("data", onData);
      child.stderr?.on("data", onErrData);
      child.on("error", onError);
      child.on("exit", onExit);
    });

    ctx.spawnedChildren.push(child);

    return {
      ok: true,
      detail: `已通过保活进程 (pid=${child.pid}) 锁定文件句柄: ${targetPath}`,
    };
  },
};

export const setupRuntimeBlocks = [seedCcswitchDbBlock, lockRunningExeBlock];
