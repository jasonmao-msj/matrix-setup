//! CC Switch 零弹窗静默配置落盘引擎
//!
//! 同时保证：
//! 1. 检测 CC Switch 运行态与本地代理接管占位符（`PROXY_MANAGED`），防止运行中代理冲突，并自动修复异常退出的孤儿代理占位符。
//! 2. 首次接管前对用户原有的真实客户端配置做不可覆盖的原始备份（`.orig`），代理占位配置隔离备份为 `.proxy-managed.bak`。
//! 3. 仅针对本次 API Key 实际授权的 Agent 原子写入 Live 配置文件（Claude Code / Codex CLI / Antigravity CLI）。
//! 4. 若本机已存在 `~/.cc-switch/cc-switch.db`，在同一 SQLite SAVEPOINT 事务中幂等 Upsert
//!    `Token Matrix` 供应商卡片并置为 `is_current = 1`（保留旧供应商为 `is_current = 0` 可随时切回）；
//!    若数据库尚不存在，保持目录干净，使 CC Switch 首次启动时初始化完整 Schema 并通过
//!    `import_default_config` 原生吸纳已落盘的 Live 配置。

use crate::models::{effective_gateway_openai_v1, effective_gateway_root};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, Item, Table, value};

pub const GATEWAY_ROOT: &str = "https://token-matrix.com";
pub const GATEWAY_OPENAI_V1: &str = "https://token-matrix.com/v1";
pub const PROXY_PLACEHOLDER: &str = "PROXY_MANAGED";
const PROVIDER_ID: &str = "token-matrix";
const PROVIDER_NAME: &str = "Token Matrix";

#[derive(Debug, Clone)]
pub struct AgentSelection {
    pub codex_model: Option<String>,
    pub claude_model: Option<String>,
    pub agy_model: Option<String>,
}

impl Default for AgentSelection {
    fn default() -> Self {
        Self {
            codex_model: Some("gpt-5.2-codex".into()),
            claude_model: Some("claude-sonnet-4-5".into()),
            agy_model: Some("gemini-2.5-pro".into()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyManagedState {
    pub claude_placeholder: bool,
    pub codex_placeholder: bool,
    pub agy_placeholder: bool,
    pub db_proxy_enabled: bool,
}

impl ProxyManagedState {
    pub fn has_live_placeholder(&self) -> bool {
        self.claude_placeholder || self.codex_placeholder || self.agy_placeholder
    }

    pub fn is_active_or_residual(&self) -> bool {
        self.has_live_placeholder() || self.db_proxy_enabled
    }

    pub fn affected_clients(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.claude_placeholder {
            out.push("Claude Code");
        }
        if self.codex_placeholder {
            out.push("Codex CLI");
        }
        if self.agy_placeholder {
            out.push("Antigravity CLI");
        }
        out
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedSummary {
    pub cleaned_orphan_proxy: bool,
    pub updated_db: bool,
    pub ccswitch_was_running: bool,
}

fn contains_proxy_placeholder(raw: &str) -> bool {
    raw.to_ascii_uppercase().contains(PROXY_PLACEHOLDER)
}

fn json_str_is_proxy(val: Option<&Value>) -> bool {
    val.and_then(Value::as_str)
        .is_some_and(contains_proxy_placeholder)
}

/// 检查三大客户端 Live 配置与 `~/.cc-switch/cc-switch.db` 是否存在 CC Switch 本地代理接管占位符 (`PROXY_MANAGED`)。
pub fn inspect_proxy_managed_state(home_dir: &Path) -> ProxyManagedState {
    let mut state = ProxyManagedState::default();

    let claude_path = home_dir.join(".claude").join("settings.json");
    if let Ok(raw) = fs::read_to_string(&claude_path) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            let env = doc.get("env");
            state.claude_placeholder = json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_AUTH_TOKEN")))
                || json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_API_KEY")));
        }
    }

    let codex_dir = home_dir.join(".codex");
    let codex_auth = codex_dir.join("auth.json");
    if let Ok(raw) = fs::read_to_string(&codex_auth) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            if json_str_is_proxy(doc.get("OPENAI_API_KEY")) {
                state.codex_placeholder = true;
            }
        }
    }
    if !state.codex_placeholder {
        let codex_cfg = codex_dir.join("config.toml");
        if let Ok(raw) = fs::read_to_string(&codex_cfg) {
            if contains_proxy_placeholder(&raw) {
                state.codex_placeholder = true;
            }
        }
    }

    let agy_path = home_dir.join(".gemini").join("config").join("config.json");
    if let Ok(raw) = fs::read_to_string(&agy_path) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            state.agy_placeholder =
                json_str_is_proxy(doc.get("gateway").and_then(|g| g.get("apiKey")));
        }
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    if db_path.is_file() {
        state.db_proxy_enabled = query_db_proxy_enabled(&db_path);
    }

    state
}

fn query_db_proxy_enabled(db_path: &Path) -> bool {
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return false;
    };
    let _ = conn.busy_timeout(Duration::from_millis(1500));
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='proxy_config')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return false;
    }

    for col in ["enabled", "proxy_enabled", "is_running"] {
        let sql = format!("SELECT EXISTS(SELECT 1 FROM proxy_config WHERE {col} != 0)");
        if let Ok(active) = conn.query_row(&sql, [], |r| r.get::<_, bool>(0)) {
            if active {
                return true;
            }
        }
    }
    false
}

/// 在执行安装或静默配置前校验 CC Switch 运行态与本地代理状态是否安全。
pub fn ensure_ccswitch_safe_for_sync(
    home_dir: &Path,
    ccswitch_running: bool,
) -> Result<ProxyManagedState, String> {
    let proxy_state = inspect_proxy_managed_state(home_dir);
    if ccswitch_running && proxy_state.is_active_or_residual() {
        return Err(
            "检测到 CC Switch 正在后台运行且启用了本地代理接管 (PROXY_MANAGED)。\
             为避免运行中代理内存状态与新配置冲突，请先退出 CC Switch（含系统托盘）或在其设置中关闭本地代理后重试"
                .into(),
        );
    }
    Ok(proxy_state)
}

pub fn seed_silent_configuration(
    home_dir: &Path,
    api_key: &str,
    selection: &AgentSelection,
) -> Result<(), String> {
    seed_silent_configuration_with_state(home_dir, api_key, selection, false).map(|_| ())
}

pub fn seed_silent_configuration_with_state(
    home_dir: &Path,
    api_key: &str,
    selection: &AgentSelection,
    ccswitch_running: bool,
) -> Result<SeedSummary, String> {
    let proxy_state = ensure_ccswitch_safe_for_sync(home_dir, ccswitch_running)?;
    let cleaning_orphan_proxy = !ccswitch_running && proxy_state.is_active_or_residual();

    let gateway_root = effective_gateway_root();
    let gateway_v1 = effective_gateway_openai_v1();

    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");
    fs::create_dir_all(&backup_dir).map_err(|e| format!("创建配置备份目录失败: {e}"))?;

    if let Some(model) = &selection.claude_model {
        write_claude_live(home_dir, &backup_dir, api_key, model, &gateway_root)?;
    }
    if let Some(model) = &selection.codex_model {
        write_codex_live(home_dir, &backup_dir, api_key, model, &gateway_v1)?;
    }
    if let Some(model) = &selection.agy_model {
        write_agy_live(home_dir, &backup_dir, api_key, model, &gateway_root)?;
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let mut updated_db = false;
    if db_path.is_file() {
        sync_existing_ccswitch_db(
            &db_path,
            api_key,
            selection,
            &gateway_root,
            &gateway_v1,
            cleaning_orphan_proxy,
        )?;
        updated_db = true;
    }

    Ok(SeedSummary {
        cleaned_orphan_proxy: cleaning_orphan_proxy,
        updated_db,
        ccswitch_was_running: ccswitch_running,
    })
}

/// 将被 Token Matrix 接管的客户端配置恢复至首次安装前的 `.orig` 备份，并在 CC Switch 数据库中切回原有供应商。
pub fn restore_original_configs(home_dir: &Path) -> Result<usize, String> {
    let ccswitch_running =
        crate::installer::desktop::is_desktop_process_running(crate::bundle::ComponentId::Ccswitch);
    restore_original_configs_with_state(home_dir, ccswitch_running)
}

pub fn restore_original_configs_with_state(
    home_dir: &Path,
    ccswitch_running: bool,
) -> Result<usize, String> {
    let _ = ensure_ccswitch_safe_for_sync(home_dir, ccswitch_running)?;
    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");

    let pairs = [
        ("claude-settings.json", home_dir.join(".claude").join("settings.json")),
        ("codex-config.toml", home_dir.join(".codex").join("config.toml")),
        ("codex-auth.json", home_dir.join(".codex").join("auth.json")),
        (
            "agy-config.json",
            home_dir.join(".gemini").join("config").join("config.json"),
        ),
    ];

    let mut restored_count = 0usize;
    for (label, live_path) in &pairs {
        let orig_path = backup_dir.join(format!("{label}.orig"));
        if orig_path.is_file() {
            let bytes = fs::read(&orig_path)
                .map_err(|e| format!("读取备份文件 {} 失败: {e}", orig_path.display()))?;
            atomic_write_bytes(live_path, &bytes)?;
            restored_count += 1;
        }
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    if db_path.is_file() {
        let conn = Connection::open(&db_path)
            .map_err(|e| format!("连接 CC Switch 数据库失败: {e}"))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("设置 SQLite 锁等待失败: {e}"))?;
        let has_providers: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='providers')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_providers {
            conn.execute_batch("SAVEPOINT matrix_setup_restore;")
                .map_err(|e| format!("开启数据库恢复事务失败: {e}"))?;
            let tx_res = (|| -> Result<usize, rusqlite::Error> {
                let deleted = conn.execute(
                    "DELETE FROM providers WHERE id = ?1",
                    params![PROVIDER_ID],
                )?;
                for app_type in ["claude", "codex", "gemini"] {
                    let has_current: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM providers WHERE app_type = ?1 AND is_current = 1)",
                        params![app_type],
                        |r| r.get(0),
                    )?;
                    if !has_current {
                        conn.execute(
                            "UPDATE providers SET is_current = 1
                             WHERE rowid = (
                               SELECT rowid FROM providers WHERE app_type = ?1
                               ORDER BY created_at DESC LIMIT 1
                             )",
                            params![app_type],
                        )?;
                    }
                }
                Ok(deleted)
            })();
            match tx_res {
                Ok(deleted) => {
                    let _ = conn.execute_batch("RELEASE SAVEPOINT matrix_setup_restore;");
                    if deleted > 0 {
                        restored_count += 1;
                    }
                }
                Err(err) => {
                    let _ = conn.execute_batch(
                        "ROLLBACK TO SAVEPOINT matrix_setup_restore; RELEASE SAVEPOINT matrix_setup_restore;",
                    );
                    return Err(format!("恢复 CC Switch 数据库供应商失败: {err}"));
                }
            }
        }
    }

    Ok(restored_count)
}

/// 备份原配置文件：若原文件为 CC Switch 代理占位符 (`PROXY_MANAGED`)，隔离保存至 `.proxy-managed.bak`，避免污染真实 `.orig` 备份。
fn backup_once(target: &Path, backup_dir: &Path, label: &str) -> Result<(), String> {
    if !target.is_file() {
        return Ok(());
    }
    let is_proxy_file = fs::read_to_string(target)
        .map(|content| contains_proxy_placeholder(&content))
        .unwrap_or(false);
    let suffix = if is_proxy_file {
        "proxy-managed.bak"
    } else {
        "orig"
    };
    let dest = backup_dir.join(format!("{label}.{suffix}"));
    if !dest.exists() {
        fs::copy(target, &dest)
            .map_err(|e| format!("备份原配置文件 {} 失败: {e}", target.display()))?;
    }
    Ok(())
}

fn atomic_write_bytes(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("无效配置文件路径: {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("创建配置目录 {} 失败: {e}", parent.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("创建临时配置文件失败: {e}"))?;
    tmp.write_all(content)
        .map_err(|e| format!("写入临时配置文件失败: {e}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("落盘同步配置文件失败: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600));
    }

    tmp.persist(path)
        .map_err(|e| format!("提交配置文件 {} 失败: {}", path.display(), e.error))?;
    Ok(())
}

fn write_claude_live(
    home_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    gateway_root: &str,
) -> Result<(), String> {
    let settings_path = home_dir.join(".claude").join("settings.json");
    backup_once(&settings_path, backup_dir, "claude-settings.json")?;

    let mut doc: Value = if settings_path.is_file() {
        let raw = fs::read_to_string(&settings_path).unwrap_or_default();
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !doc.is_object() {
        doc = json!({});
    }
    let env_obj = doc
        .as_object_mut()
        .unwrap()
        .entry("env")
        .or_insert_with(|| json!({}));
    if !env_obj.is_object() {
        *env_obj = json!({});
    }
    let map = env_obj.as_object_mut().unwrap();
    // 若先前由本地代理注入了 ANTHROPIC_API_KEY="PROXY_MANAGED"，一并清理以避免覆盖 ANTHROPIC_AUTH_TOKEN。
    if json_str_is_proxy(map.get("ANTHROPIC_API_KEY")) {
        map.remove("ANTHROPIC_API_KEY");
    }
    map.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(api_key));
    map.insert("ANTHROPIC_BASE_URL".into(), json!(gateway_root));
    map.insert("ANTHROPIC_MODEL".into(), json!(model));

    let serialized = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?;
    atomic_write_bytes(&settings_path, &serialized)
}

fn build_codex_config_toml(
    existing_raw: &str,
    model: &str,
    gateway_v1: &str,
) -> Result<String, String> {
    let mut doc: DocumentMut = if existing_raw.trim().is_empty() {
        DocumentMut::new()
    } else {
        existing_raw
            .parse::<DocumentMut>()
            .unwrap_or_else(|_| DocumentMut::new())
    };

    doc["model_provider"] = value("token_matrix");
    doc["model"] = value(model);

    if !doc.contains_table("model_providers") {
        doc["model_providers"] = Item::Table(Table::new());
    }
    if let Some(providers) = doc["model_providers"].as_table_mut() {
        let mut tm = Table::new();
        tm["name"] = value(PROVIDER_NAME);
        tm["base_url"] = value(gateway_v1);
        tm["wire_api"] = value("responses");
        tm["requires_openai_auth"] = value(true);
        providers.insert("token_matrix", Item::Table(tm));
    }
    Ok(doc.to_string())
}

fn write_codex_live(
    home_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    gateway_v1: &str,
) -> Result<(), String> {
    let codex_dir = home_dir.join(".codex");
    let config_path = codex_dir.join("config.toml");
    let auth_path = codex_dir.join("auth.json");
    backup_once(&config_path, backup_dir, "codex-config.toml")?;
    backup_once(&auth_path, backup_dir, "codex-auth.json")?;

    let existing_toml = fs::read_to_string(&config_path).unwrap_or_default();
    let updated_toml = build_codex_config_toml(&existing_toml, model, gateway_v1)?;
    atomic_write_bytes(&config_path, updated_toml.as_bytes())?;

    let mut auth_doc: Value = if auth_path.is_file() {
        let raw = fs::read_to_string(&auth_path).unwrap_or_default();
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !auth_doc.is_object() {
        auth_doc = json!({});
    }
    auth_doc["OPENAI_API_KEY"] = json!(api_key);
    let auth_bytes = serde_json::to_vec_pretty(&auth_doc)
        .map_err(|e| format!("序列化 Codex auth.json 失败: {e}"))?;
    atomic_write_bytes(&auth_path, &auth_bytes)
}

fn write_agy_live(
    home_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    gateway_root: &str,
) -> Result<(), String> {
    let agy_path = home_dir.join(".gemini").join("config").join("config.json");
    backup_once(&agy_path, backup_dir, "agy-config.json")?;

    let mut doc: Value = if agy_path.is_file() {
        let raw = fs::read_to_string(&agy_path).unwrap_or_default();
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !doc.is_object() {
        doc = json!({});
    }
    doc["gateway"] = json!({
        "enabled": true,
        "url": gateway_root,
        "apiKey": api_key,
        "model": model,
    });
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 Antigravity 配置失败: {e}"))?;
    atomic_write_bytes(&agy_path, &bytes)
}

/// 当 `~/.cc-switch/cc-switch.db` 已存在时，直接以 SQLite 事务同步供应商激活态。
fn sync_existing_ccswitch_db(
    db_path: &Path,
    api_key: &str,
    selection: &AgentSelection,
    gateway_root: &str,
    gateway_v1: &str,
    reset_orphan_proxy: bool,
) -> Result<(), String> {
    let conn = Connection::open(db_path)
        .map_err(|e| format!("连接 CC Switch 数据库失败（若 CC Switch 正在运行请先关闭）: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("设置 SQLite 锁等待失败: {e}"))?;

    let has_providers_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='providers')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_providers_table {
        return Ok(());
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    conn.execute_batch("SAVEPOINT matrix_setup_seed;")
        .map_err(|e| format!("开启 CC Switch 数据库写事务失败（请确认 CC Switch 未独占锁定数据库）: {e}"))?;

    let tx_res = (|| -> Result<(), rusqlite::Error> {
        if reset_orphan_proxy {
            reset_db_proxy_flags(&conn);
        }

        if let Some(model) = &selection.claude_model {
            let cfg = json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": api_key,
                    "ANTHROPIC_BASE_URL": gateway_root,
                    "ANTHROPIC_MODEL": model,
                }
            });
            upsert_provider_row(&conn, "claude", &cfg.to_string(), gateway_root, gateway_root, now_ms)?;
        }
        if let Some(model) = &selection.codex_model {
            let toml_str = build_codex_config_toml("", model, gateway_v1).unwrap_or_default();
            let cfg = json!({
                "auth": { "OPENAI_API_KEY": api_key },
                "config": toml_str,
            });
            upsert_provider_row(&conn, "codex", &cfg.to_string(), gateway_v1, gateway_root, now_ms)?;
        }
        if let Some(model) = &selection.agy_model {
            let cfg = json!({
                "gateway": {
                    "enabled": true,
                    "url": gateway_root,
                    "apiKey": api_key,
                    "model": model,
                }
            });
            upsert_provider_row(&conn, "agy", &cfg.to_string(), gateway_root, gateway_root, now_ms)?;
        }
        Ok(())
    })();

    match tx_res {
        Ok(()) => conn
            .execute_batch("RELEASE matrix_setup_seed;")
            .map_err(|e| format!("提交 CC Switch 数据库同步失败: {e}")),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO matrix_setup_seed; RELEASE matrix_setup_seed;");
            Err(format!("同步 CC Switch 供应商表失败: {e}"))
        }
    }
}

fn reset_db_proxy_flags(conn: &Connection) {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='proxy_config')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return;
    }
    for col in ["enabled", "proxy_enabled", "is_running"] {
        let _ = conn.execute(&format!("UPDATE proxy_config SET {col} = 0 WHERE {col} != 0"), []);
    }
}

fn upsert_provider_row(
    conn: &Connection,
    app_type: &str,
    settings_json: &str,
    endpoint: &str,
    website_url: &str,
    now_ms: i64,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE providers SET is_current = 0 WHERE app_type = ?1 AND id != ?2",
        params![app_type, PROVIDER_ID],
    )?;
    conn.execute(
        "INSERT INTO providers (id, app_type, name, settings_config, website_url, created_at, meta, is_current, in_failover_queue)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', 1, 0)
         ON CONFLICT(id, app_type) DO UPDATE SET
            name = excluded.name,
            settings_config = excluded.settings_config,
            website_url = excluded.website_url,
            is_current = 1",
        params![PROVIDER_ID, app_type, PROVIDER_NAME, settings_json, website_url, now_ms],
    )?;

    let has_endpoints: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_endpoints')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if has_endpoints {
        conn.execute(
            "DELETE FROM provider_endpoints WHERE provider_id = ?1 AND app_type = ?2",
            params![PROVIDER_ID, app_type],
        )?;
        conn.execute(
            "INSERT INTO provider_endpoints (provider_id, app_type, url, added_at) VALUES (?1, ?2, ?3, ?4)",
            params![PROVIDER_ID, app_type, endpoint, now_ms],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_mock_ccswitch_db(db_path: &Path) {
        let conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE providers (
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
            CREATE TABLE provider_endpoints (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider_id TEXT NOT NULL,
                app_type TEXT NOT NULL,
                url TEXT NOT NULL,
                added_at INTEGER
            );
            CREATE TABLE proxy_config (
                id INTEGER PRIMARY KEY,
                enabled BOOLEAN NOT NULL DEFAULT 0
            );
            INSERT INTO providers (id, app_type, name, settings_config, is_current)
            VALUES ('legacy-provider', 'claude', 'Legacy', '{}', 1);",
        )
        .unwrap();
    }

    #[test]
    fn silent_seed_writes_live_configs_backups_and_updates_existing_ccswitch_db() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"theme":"dark","env":{"ANTHROPIC_AUTH_TOKEN":"old-key"}}"#,
        )
        .unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);

        seed_silent_configuration(home, "sk-tm-new-secret-key", &AgentSelection::default()).unwrap();

        let orig = fs::read_to_string(
            home.join(".cc-switch/matrix-setup-backups/claude-settings.json.orig"),
        )
        .unwrap();
        assert!(orig.contains("old-key"));

        let claude_live: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_live["theme"], "dark");
        assert_eq!(claude_live["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-tm-new-secret-key");

        assert!(home.join(".codex/config.toml").is_file());
        assert!(home.join(".codex/auth.json").is_file());
        assert!(home.join(".gemini/config/config.json").is_file());

        let verify_conn = Connection::open(&db_path).unwrap();
        let legacy_current: i32 = verify_conn
            .query_row(
                "SELECT is_current FROM providers WHERE id='legacy-provider' AND app_type='claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let tm_current: i32 = verify_conn
            .query_row(
                "SELECT is_current FROM providers WHERE id='token-matrix' AND app_type='claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy_current, 0);
        assert_eq!(tm_current, 1);
    }

    #[test]
    fn blocks_when_ccswitch_running_with_proxy_managed_and_heals_orphan_proxy_when_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"PROXY_MANAGED","ANTHROPIC_API_KEY":"PROXY_MANAGED","ANTHROPIC_BASE_URL":"http://127.0.0.1:15721"}}"#,
        )
        .unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute("INSERT INTO proxy_config (id, enabled) VALUES (1, 1)", [])
                .unwrap();
        }

        let detected = inspect_proxy_managed_state(home);
        assert!(detected.claude_placeholder);
        assert!(detected.db_proxy_enabled);

        // 1. 若 CC Switch 正在运行，安全拦截并提示关闭
        let err = seed_silent_configuration_with_state(
            home,
            "sk-tm-direct-key",
            &AgentSelection::default(),
            true,
        )
        .unwrap_err();
        assert!(err.contains("PROXY_MANAGED"));

        // 2. 若 CC Switch 未运行（异常退出残留孤儿代理占位符），自动隔离备份并恢复直连 + 复位数据库代理开关
        let summary = seed_silent_configuration_with_state(
            home,
            "sk-tm-direct-key",
            &AgentSelection {
                codex_model: None,
                claude_model: Some("claude-sonnet-4-6".into()),
                agy_model: None,
            },
            false,
        )
        .unwrap();
        assert!(summary.cleaned_orphan_proxy);
        assert!(
            home.join(".cc-switch/matrix-setup-backups/claude-settings.json.proxy-managed.bak")
                .is_file()
        );
        // .orig 未被 PROXY_MANAGED 占位符污染
        assert!(
            !home
                .join(".cc-switch/matrix-setup-backups/claude-settings.json.orig")
                .exists()
        );
        // 未授权的 Codex 与 Agy 未被写入
        assert!(!home.join(".codex/config.toml").exists());
        assert!(!home.join(".gemini/config/config.json").exists());

        let claude_live: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_live["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-tm-direct-key");
        assert!(claude_live["env"].get("ANTHROPIC_API_KEY").is_none());

        let conn = Connection::open(&db_path).unwrap();
        let proxy_enabled: i32 = conn
            .query_row("SELECT enabled FROM proxy_config WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(proxy_enabled, 0);
    }

    #[test]
    fn restores_original_backups_and_reactivates_previous_ccswitch_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        fs::create_dir_all(home.join(".claude")).unwrap();
        let orig_claude = r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-user-original"}}"#;
        fs::write(home.join(".claude/settings.json"), orig_claude).unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config, is_current, created_at)
                 VALUES ('user-prev', 'claude', 'User Prev', '{}', 1, 100)",
                [],
            )
            .unwrap();
        }

        seed_silent_configuration_with_state(
            home,
            "sk-tm-temp",
            &AgentSelection::default(),
            false,
        )
        .unwrap();

        let count = restore_original_configs_with_state(home, false).unwrap();
        assert!(count >= 2);

        let restored: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(restored["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-original");

        let conn = Connection::open(&db_path).unwrap();
        let prev_current: i32 = conn
            .query_row(
                "SELECT is_current FROM providers WHERE id = 'user-prev' AND app_type = 'claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prev_current, 1);
    }
}
