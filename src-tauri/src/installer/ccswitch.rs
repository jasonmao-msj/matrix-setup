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

mod codex;
mod native;
#[cfg(test)]
mod native_tests;
use native::Native;
#[cfg(test)]
mod compatibility_tests;

use crate::bundle::ComponentId;
use crate::models::{effective_gateway_openai_v1, effective_gateway_root};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value as TomlValue, value};

pub const GATEWAY_ROOT: &str = "https://token-matrix.com";
pub const GATEWAY_OPENAI_V1: &str = "https://token-matrix.com/v1";
pub const PROXY_PLACEHOLDER: &str = "PROXY_MANAGED";
pub const PROVIDER_ID: &str = "token-matrix";
const PROVIDER_NAME: &str = "Token Matrix";
pub const PRE_INSTALL_PROVIDER_ID: &str = "pre-install-backup";
const PRE_INSTALL_PROVIDER_NAME: &str = "安装前原配置";
const CODEX_MODEL_CATALOG_FILE: &str = "token-matrix-model-catalog.json";
const CODEX_PROVIDER_ID: &str = "OpenAI";
const CODEX_ACTOR_AUTH_HEADER: &str = "x-openai-actor-authorization";
const CODEX_ACTOR_AUTH_VALUE: &str = "local-image-extension";
const DEFAULT_CODEX_CONTEXT_WINDOW: u64 = 200_000;
const DEFAULT_GROK_CONTEXT_WINDOW: i64 = 500_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaudeCatalogItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeTierModels {
    pub opus: Option<String>,
    pub sonnet: Option<String>,
    pub haiku: Option<String>,
    pub fable: Option<String>,
    pub opus_name: Option<String>,
    pub sonnet_name: Option<String>,
    pub haiku_name: Option<String>,
    pub fable_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcSwitchConfigDirs {
    pub claude_dir: PathBuf,
    pub codex_dir: PathBuf,
    pub agy_config_dir: PathBuf,
    pub grok_dir: PathBuf,
}

fn expand_tilde_path(raw: &str, home_dir: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return Some(home_dir.to_path_buf());
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return Some(home_dir.join(rest));
    }
    Some(PathBuf::from(trimmed))
}

/// 读取 `~/.cc-switch/settings.json` 中的自定义客户端配置目录覆写（`claudeConfigDir` / `codexConfigDir` / `agyConfigDir` / `grokConfigDir`），
/// 未配置或无效时自动回落至默认 `~/.claude`、`~/.codex`、`~/.gemini/config`、`~/.grok`。
pub fn resolve_ccswitch_config_dir_overrides(home_dir: &Path) -> CcSwitchConfigDirs {
    let mut dirs = CcSwitchConfigDirs {
        claude_dir: home_dir.join(".claude"),
        codex_dir: home_dir.join(".codex"),
        agy_config_dir: home_dir.join(".gemini").join("config"),
        grok_dir: home_dir.join(".grok"),
    };
    let settings_path = home_dir.join(".cc-switch").join("settings.json");
    let Ok(raw) = fs::read_to_string(&settings_path) else {
        return dirs;
    };
    let Ok(doc) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return dirs;
    };
    if let Some(custom) = doc
        .get("claudeConfigDir")
        .and_then(Value::as_str)
        .and_then(|s| expand_tilde_path(s, home_dir))
    {
        dirs.claude_dir = custom;
    }
    if let Some(custom) = doc
        .get("codexConfigDir")
        .and_then(Value::as_str)
        .and_then(|s| expand_tilde_path(s, home_dir))
    {
        dirs.codex_dir = custom;
    }
    if let Some(custom) = doc
        .get("agyConfigDir")
        .and_then(Value::as_str)
        .and_then(|s| expand_tilde_path(s, home_dir))
    {
        dirs.agy_config_dir = custom;
    }
    if let Some(custom) = doc
        .get("grokConfigDir")
        .and_then(Value::as_str)
        .and_then(|s| expand_tilde_path(s, home_dir))
    {
        dirs.grok_dir = custom;
    }
    dirs
}

#[derive(Debug, Clone)]
pub struct AgentSelection {
    pub codex_model: Option<String>,
    pub codex_models: Vec<String>,
    /// 经探活就绪的 Codex 在线目录地址（如 `https://www.token-matrix.com/api/catalog/codex`）；
    /// 为 `Some` 时写入 `model_catalog_url` 并移除静态 `model_catalog_json` 以启用原生在线发现；
    /// 为 `None` 时自动降级写本地 `token-matrix-model-catalog.json`。
    pub codex_remote_catalog_url: Option<String>,
    pub claude_model: Option<String>,
    pub claude_tiers: ClaudeTierModels,
    /// 安装/迁移时用于预热 `~/.claude/cache/gateway-models.json` 的官网精选 Claude 目录，
    /// 避免弱网冷启动首轮异步拉取尚未完成时模型列表滞后。
    pub claude_catalog: Vec<ClaudeCatalogItem>,
    /// 是否经探活确认网关入口 `GET /v1/models`（带 `anthropic-version`）已切换至官网精简 Claude 目录。
    /// 仅在为 `true` 时写入 `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY="1"` 与初始缓存，
    /// 确保服务端尚未切流前绝不把主站几十个历史 Claude 模型倒灌进用户 Orca 下拉列表。
    pub claude_gateway_discovery_enabled: bool,
    pub agy_model: Option<String>,
    pub grok_model: Option<String>,
}

impl Default for AgentSelection {
    fn default() -> Self {
        Self {
            codex_model: Some("gpt-5.2-codex".into()),
            codex_models: vec!["gpt-5.2-codex".into()],
            codex_remote_catalog_url: None,
            claude_model: Some("claude-sonnet-4-5".into()),
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: Some("gemini-2.5-pro".into()),
            grok_model: Some("grok-4.7".into()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyManagedState {
    pub claude_placeholder: bool,
    pub codex_placeholder: bool,
    pub agy_placeholder: bool,
    pub grok_placeholder: bool,
    pub db_proxy_enabled: bool,
}

impl ProxyManagedState {
    pub fn has_live_placeholder(&self) -> bool {
        self.claude_placeholder
            || self.codex_placeholder
            || self.agy_placeholder
            || self.grok_placeholder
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
        if self.grok_placeholder {
            out.push("Grok Build");
        }
        out
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedSummary {
    pub cleaned_orphan_proxy: bool,
    pub updated_db: bool,
    pub ccswitch_was_running: bool,
    pub cleaned_legacy_codex_providers: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliConfigCleanupSummary {
    pub restored_backup: bool,
    pub cleaned_live: bool,
    pub updated_db: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliConfigMode {
    TokenMatrix,
    Original,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliProviderOption {
    pub id: String,
    pub name: String,
    pub is_current: bool,
    pub is_token_matrix: bool,
    pub is_original: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliConfigState {
    pub has_original_config: bool,
    pub mode: CliConfigMode,
    pub active_provider_id: Option<String>,
    pub active_provider_name: Option<String>,
    pub providers: Vec<CliProviderOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliSwitchOutcome {
    pub mode: CliConfigMode,
    pub provider_id: String,
    pub provider_name: String,
}

fn is_codex_toml_token_matrix(raw: &str, gw_lower: &str) -> bool {
    codex::managed(raw, gw_lower)
}

fn read_optional_config(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err("无法读取现有配置，请检查文件权限后重试".into()),
    }
}

fn read_json_object(path: &Path) -> Result<Value, String> {
    let raw = read_optional_config(path)?;
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
        .ok().filter(Value::is_object)
        .ok_or_else(|| "已有 JSON 配置格式有误，未覆盖原文件".into())
}

fn matches_gateway(url: &str, gateway: &str) -> bool {
    let root = gateway.trim_end_matches('/').trim_end_matches("/v1");
    let url = url.trim().trim_end_matches('/');
    !root.is_empty() && (url.eq_ignore_ascii_case(root) || url.eq_ignore_ascii_case(&format!("{root}/v1")))
}

fn is_claude_json_token_matrix(raw: &str, gw_lower: &str) -> bool {
    let Ok(doc) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return false;
    };
    doc.get("env")
        .and_then(|e| e.get("ANTHROPIC_BASE_URL"))
        .and_then(Value::as_str)
        .is_some_and(|u| matches_gateway(u, gw_lower))
}

fn is_agy_json_token_matrix(raw: &str, gw_lower: &str) -> bool {
    let Ok(doc) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let Some(gw) = doc.get("gateway") else {
        return false;
    };
    if gw.get("enabled").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    gw.get("url")
        .and_then(Value::as_str)
        .is_some_and(|u| matches_gateway(u, gw_lower))
}

/// 判断 Grok Build `~/.grok/config.toml` 当前默认模型表是否指向 Token Matrix 网关。
pub(crate) fn is_grok_toml_token_matrix(raw: &str, gw_lower: &str) -> bool {
    if raw.trim().is_empty() {
        return false;
    }
    let Ok(doc) = raw.parse::<DocumentMut>() else {
        return false;
    };
    let default_name = doc
        .get("models")
        .and_then(|m| m.as_table_like())
        .and_then(|m| m.get("default"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(model_tbl) = doc.get("model").and_then(|m| m.as_table_like()) else {
        return false;
    };
    if let Some(name) = default_name {
        if let Some(entry) = model_tbl.get(name).and_then(|v| v.as_table_like()) {
            return entry
                .get("base_url")
                .and_then(|b| b.as_str())
                .is_some_and(|u| matches_gateway(u, gw_lower));
        }
        return false;
    }
    false
}

/// 清理所有缓存的 `.tm` 临时配置快照（在退出账号时调用，确保磁盘不残留上一账号的密钥快照）。
pub fn clear_cached_tm_snapshots(home_dir: &Path) {
    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");
    for id in ComponentId::CLIS {
        clear_cached_tm_snapshots_for_cli(&backup_dir, id);
    }
}

fn clear_cached_tm_snapshots_for_cli(backup_dir: &Path, id: ComponentId) {
    let labels: &[&str] = match id {
        ComponentId::Codex => &[
            "codex-config.toml",
            "codex-auth.json",
            "codex-model-catalog.json",
        ],
        ComponentId::Claude => &["claude-settings.json"],
        ComponentId::Agy => &["agy-config.json", "agy-cli-settings.json"],
        ComponentId::Grok => &["grok-config.toml"],
        _ => return,
    };
    for label in labels {
        let tm_path = backup_dir.join(format!("{label}.tm"));
        let _ = fs::remove_file(backup_dir.join(format!("{label}.tm-dir")));
        if tm_path.is_file() {
            let _ = fs::remove_file(tm_path);
        }
    }
}

fn snapshot_live_tm_files_for_cli(
    home_dir: &Path,
    cfg_dirs: &CcSwitchConfigDirs,
    backup_dir: &Path,
    id: ComponentId,
    gw_lower: &str,
) -> Result<(), String> {
    fs::create_dir_all(backup_dir).map_err(|e| format!("创建配置备份目录失败: {e}"))?;
    match id {
        ComponentId::Codex => {
            let cfg_path = cfg_dirs.codex_dir.join("config.toml");
            let raw_cfg = fs::read_to_string(&cfg_path).unwrap_or_default();
            if !is_codex_toml_token_matrix(&raw_cfg, gw_lower) {
                return Ok(());
            }
            for (label, path) in [
                ("codex-config.toml", cfg_path),
                (
                    "codex-model-catalog.json",
                    cfg_dirs.codex_dir.join(CODEX_MODEL_CATALOG_FILE),
                ),
            ] {
                let tm_snap = backup_dir.join(format!("{label}.tm"));
                if path.is_file() {
                    if let Ok(bytes) = fs::read(&path) {
                        atomic_write_bytes(&tm_snap, &bytes)?;
                    }
                } else if label == "codex-model-catalog.json" && tm_snap.is_file() {
                    // 在线目录模式下不应残留旧的静态 catalog 快照，避免切回时误恢复静态文件
                    let _ = fs::remove_file(&tm_snap);
                }
            }
        }
        ComponentId::Claude => {
            let settings_path = cfg_dirs.claude_dir.join("settings.json");
            let raw = fs::read_to_string(&settings_path).unwrap_or_default();
            if is_claude_json_token_matrix(&raw, gw_lower) {
                Native::for_client(cfg_dirs, id).unwrap().save_snapshot(backup_dir, raw.as_bytes())?;
            }
        }
        ComponentId::Agy => {
            let agy_path = cfg_dirs.agy_config_dir.join("config.json");
            let raw = fs::read_to_string(&agy_path).unwrap_or_default();
            if !is_agy_json_token_matrix(&raw, gw_lower) {
                return Ok(());
            }
            Native::for_client(cfg_dirs, id).unwrap().save_snapshot(backup_dir, raw.as_bytes())?;
            let cli_settings = home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            if cli_settings.is_file() {
                if let Ok(bytes) = fs::read(&cli_settings) {
                    atomic_write_bytes(&backup_dir.join("agy-cli-settings.json.tm"), &bytes)?;
                }
            }
        }
        ComponentId::Grok => {
            let grok_path = cfg_dirs.grok_dir.join("config.toml");
            let raw = fs::read_to_string(&grok_path).unwrap_or_default();
            if is_grok_toml_token_matrix(&raw, gw_lower) {
                Native::for_client(cfg_dirs, id).unwrap().save_snapshot(backup_dir, raw.as_bytes())?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn app_type_for_cli(id: ComponentId) -> Option<&'static str> {
    id.descriptor().ccswitch_app_type
}

fn settings_pointer_for_cli(id: ComponentId) -> Option<&'static str> {
    id.descriptor().ccswitch_pointer_key
}

fn provider_settings_points_to_tm(app_type: &str, settings_config: &str, gw_lower: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(settings_config) else {
        return settings_config.to_ascii_lowercase().contains(gw_lower);
    };
    match app_type {
        "codex" => val
            .get("config")
            .and_then(Value::as_str)
            .is_some_and(|raw| is_codex_toml_token_matrix(raw, gw_lower)),
        "claude" => is_claude_json_token_matrix(settings_config, gw_lower),
        "agy" => is_agy_json_token_matrix(settings_config, gw_lower),
        "grokbuild" => val
            .get("config")
            .and_then(Value::as_str)
            .is_some_and(|raw| is_grok_toml_token_matrix(raw, gw_lower)),
        _ => settings_config.to_ascii_lowercase().contains(gw_lower),
    }
}

fn read_ccswitch_providers_for_app(
    home_dir: &Path,
    app_type: &str,
    gw_lower: &str,
) -> Vec<CliProviderOption> {
    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    if !db_path.is_file() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(Duration::from_millis(1500));
    let has_providers: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='providers')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_providers {
        return Vec::new();
    }

    let sql = "SELECT id, name, settings_config, is_current
               FROM providers
               WHERE app_type = ?1
               ORDER BY COALESCE(sort_index, 999999) ASC, COALESCE(created_at, 0) ASC, rowid ASC";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![app_type], |row| {
        let id: String = row.get(0)?;
        let name: String = row.get(1)?;
        let settings_cfg: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        let is_current: bool = row.get::<_, i64>(3).unwrap_or(0) != 0;
        Ok((id, name, settings_cfg, is_current))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in rows.flatten() {
        let (id, name, settings_cfg, is_current) = item;
        let is_token_matrix =
            id == PROVIDER_ID || provider_settings_points_to_tm(app_type, &settings_cfg, gw_lower);
        let is_original = id == PRE_INSTALL_PROVIDER_ID;
        out.push(CliProviderOption {
            id,
            name,
            is_current,
            is_token_matrix,
            is_original,
        });
    }
    out
}

/// 探测单个受管 CLI 的真实配置状态（以 CC Switch 数据库为单一真相源，并核对磁盘 Live 配置，无数据库时兼容 `.orig` 降级）。
pub fn inspect_cli_config_state(home_dir: &Path, id: ComponentId) -> CliConfigState {
    let Some(app_type) = app_type_for_cli(id) else {
        return CliConfigState {
            has_original_config: false,
            mode: CliConfigMode::TokenMatrix,
            active_provider_id: None,
            active_provider_name: None,
            providers: Vec::new(),
        };
    };
    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    let gw_lower = effective_gateway_root().to_ascii_lowercase();

    let (has_orig_backup, live_is_tm, live_matches_orig, live_has_content) = match id {
        ComponentId::Codex => {
            let cfg_orig = backup_dir.join("codex-config.toml.orig");
            let auth_orig = backup_dir.join("codex-auth.json.orig");
            let orig_cfg_raw = fs::read_to_string(&cfg_orig).unwrap_or_default();
            let has_login = auth_orig.is_file() || cfg_dirs.codex_dir.join("auth.json").is_file();
            let orig_valid = (!orig_cfg_raw.trim().is_empty()
                && !is_codex_toml_token_matrix(&orig_cfg_raw, &gw_lower))
                || (orig_cfg_raw.trim().is_empty() && has_login);
            let live_cfg = fs::read_to_string(cfg_dirs.codex_dir.join("config.toml"))
                .unwrap_or_default();
            let matches_orig = if cfg_orig.is_file() {
                codex::same_route(&live_cfg, &orig_cfg_raw)
            } else if orig_valid {
                codex::native_config(&live_cfg)
            } else {
                false
            };
            (
                orig_valid,
                is_codex_toml_token_matrix(&live_cfg, &gw_lower),
                matches_orig,
                !live_cfg.trim().is_empty(),
            )
        }
        ComponentId::Claude => {
            let orig = backup_dir.join("claude-settings.json.orig");
            let orig_raw = fs::read_to_string(&orig).unwrap_or_default();
            let local = backup_dir.join("claude-settings.local.json.orig");
            let local_only = !orig.exists() && local.is_file();
            let orig_valid = local_only || (!orig_raw.trim().is_empty()
                && !is_claude_json_token_matrix(&orig_raw, &gw_lower));
            let live = fs::read_to_string(cfg_dirs.claude_dir.join("settings.json"))
                .unwrap_or_default();
            let matches_orig = if local_only {
                fs::read(&local).is_ok_and(|prior| {
                    fs::read(cfg_dirs.claude_dir.join("settings.local.json")).is_ok_and(|now| now == prior)
                })
            } else { orig_valid && live.trim() == orig_raw.trim() };
            (
                orig_valid,
                is_claude_json_token_matrix(&live, &gw_lower),
                matches_orig,
                !live.trim().is_empty(),
            )
        }
        ComponentId::Agy => {
            let agy_orig = backup_dir.join("agy-config.json.orig");
            let cli_orig = backup_dir.join("agy-cli-settings.json.orig");
            let agy_orig_raw = fs::read_to_string(&agy_orig).unwrap_or_default();
            let agy_orig_valid = !agy_orig_raw.trim().is_empty()
                && !is_agy_json_token_matrix(&agy_orig_raw, &gw_lower);
            let cli_orig_valid = cli_orig.is_file()
                && !fs::read_to_string(&cli_orig)
                    .unwrap_or_default()
                    .trim()
                    .is_empty();
            let live = fs::read_to_string(cfg_dirs.agy_config_dir.join("config.json"))
                .unwrap_or_default();
            let matches_orig = if agy_orig_valid {
                live.trim() == agy_orig_raw.trim()
            } else if cli_orig_valid {
                live.trim().is_empty()
            } else {
                false
            };
            (
                agy_orig_valid || cli_orig_valid,
                is_agy_json_token_matrix(&live, &gw_lower),
                matches_orig,
                !live.trim().is_empty(),
            )
        }
        ComponentId::Grok => {
            let orig = backup_dir.join("grok-config.toml.orig");
            let orig_raw = fs::read_to_string(&orig).unwrap_or_default();
            let orig_valid = !orig_raw.trim().is_empty()
                && !is_grok_toml_token_matrix(&orig_raw, &gw_lower);
            let live = fs::read_to_string(cfg_dirs.grok_dir.join("config.toml"))
                .unwrap_or_default();
            let matches_orig = orig_valid && live.trim() == orig_raw.trim();
            (
                orig_valid,
                is_grok_toml_token_matrix(&live, &gw_lower),
                matches_orig,
                !live.trim().is_empty(),
            )
        }
        _ => (false, false, false, false),
    };

    let mut providers = read_ccswitch_providers_for_app(home_dir, app_type, &gw_lower);
    let candidate = Native::candidate(home_dir, &cfg_dirs, id, &backup_dir)
        .filter(|entry| providers.iter().all(|p| !p.is_original || p.name == entry.name));
    let native = candidate.as_ref().filter(|entry| {
        entry.extra_settings_clear(home_dir, &cfg_dirs)
            && (live_is_tm || (entry.same_directory(&backup_dir)
                && entry.snapshot(&backup_dir).is_file() && entry.is_default(&entry.live)))
    });
    // 从自定义中转切换时，不展示无法安全应用的官方卡片。
    if let Some(entry) = candidate.as_ref().filter(|_| native.is_none()) {
        providers.retain(|p| !p.is_original || p.name != entry.name);
    }
    let has_orig_backup = native.is_some() || (has_orig_backup && (candidate.is_none() || live_matches_orig));
    let live_matches_orig = native.map_or(live_matches_orig, |entry| entry.is_default(&entry.live));

    // 若存在 .orig 备份但 CC Switch 数据库中尚无其他非 Token Matrix 卡片，补齐原配置入口
    if has_orig_backup
        && !providers.is_empty()
        && !providers.iter().any(|p| p.is_original)
        && (native.is_some() || id == ComponentId::Codex || !providers.iter().any(|p| !p.is_token_matrix))
    {
        providers.push(CliProviderOption {
            id: PRE_INSTALL_PROVIDER_ID.into(),
            name: PRE_INSTALL_PROVIDER_NAME.into(),
            is_current: live_matches_orig,
            is_token_matrix: false,
            is_original: true,
        });
    }

    // 若本机无 CC Switch 数据库（如首次安装未启动过 CC Switch），基于 .orig 备份构造标准双项列表
    if providers.is_empty() && has_orig_backup {
        providers.push(CliProviderOption {
            id: PROVIDER_ID.into(),
            name: PROVIDER_NAME.into(),
            is_current: live_is_tm,
            is_token_matrix: true,
            is_original: false,
        });
        providers.push(CliProviderOption {
            id: PRE_INSTALL_PROVIDER_ID.into(),
            name: PRE_INSTALL_PROVIDER_NAME.into(),
            is_current: live_matches_orig,
            is_token_matrix: false,
            is_original: true,
        });
    }

    if let Some(entry) = native {
        if let Some(card) = providers.iter_mut().find(|p| p.is_original) {
            card.name = entry.name.into();
        }
    }

    if id == ComponentId::Codex && codex::chatgpt_login(&cfg_dirs.codex_dir) {
        let original = fs::read_to_string(backup_dir.join("codex-config.toml.orig")).unwrap_or_default();
        if codex::native_config(&original) {
            if let Some(card) = providers.iter_mut().find(|p| p.is_original) {
                card.name = "ChatGPT 官方".into();
            }
        } else if !providers.iter().any(|p| p.id == codex::CHATGPT_CARD) {
            let live = fs::read_to_string(cfg_dirs.codex_dir.join("config.toml")).unwrap_or_default();
            let native = !live_is_tm && codex::native_config(&live);
            if native {
                for card in &mut providers { card.is_current = false; }
            }
            providers.push(CliProviderOption {
                id: codex::CHATGPT_CARD.into(),
                name: "ChatGPT 官方".into(),
                is_current: native,
                is_token_matrix: false,
                is_original: false,
            });
        }
    }

    // 结合真实磁盘 Live 状态与 DB is_current 对账，避免手改 Live 或进程缓存导致展示失真
    if !providers.is_empty() {
        if live_is_tm {
            let tm_idx = providers
                .iter()
                .position(|p| p.id == PROVIDER_ID)
                .or_else(|| providers.iter().position(|p| p.is_token_matrix));
            if let Some(idx) = tm_idx {
                for (i, p) in providers.iter_mut().enumerate() {
                    p.is_current = i == idx;
                }
            }
        } else if live_matches_orig {
            // 仅当 DB 中尚未激活其他非 TM 卡片（如官方 Antigravity / OpenAI 卡片）时，才回退高亮 pre-install-backup，
            // 避免当安装前 .orig 恰好也是 `{}` 或空文件时篡夺已切到的官方卡片。
            let has_non_tm_active = providers.iter().any(|p| p.is_current && !p.is_token_matrix);
            if !has_non_tm_active {
                let orig_idx = providers
                    .iter()
                    .position(|p| p.id == PRE_INSTALL_PROVIDER_ID);
                if let Some(idx) = orig_idx {
                    for (i, p) in providers.iter_mut().enumerate() {
                        p.is_current = i == idx;
                    }
                }
            }
        } else {
            // Live 非 TM 且不等于 .orig：如果 DB 里当前激活项仍是 TM，说明用户手动改了外部配置，取消 TM 高亮
            if providers.iter().any(|p| p.is_current && p.is_token_matrix) {
                for p in &mut providers {
                    p.is_current = false;
                }
            }
        }
    }

    let has_original_config = has_orig_backup
        || providers.iter().any(|p| !p.is_token_matrix);

    let active_opt = providers.iter().find(|p| p.is_current).cloned();
    let (mode, active_provider_id, active_provider_name) = if live_is_tm {
        (
            CliConfigMode::TokenMatrix,
            active_opt
                .as_ref()
                .map(|p| p.id.clone())
                .or_else(|| Some(PROVIDER_ID.into())),
            active_opt
                .as_ref()
                .map(|p| p.name.clone())
                .or_else(|| Some(PROVIDER_NAME.into())),
        )
    } else if let Some(active) = active_opt {
        let mode = if active.is_original {
            CliConfigMode::Original
        } else {
            CliConfigMode::External
        };
        (mode, Some(active.id), Some(active.name))
    } else if live_matches_orig {
        (
            CliConfigMode::Original,
            Some(PRE_INSTALL_PROVIDER_ID.into()),
            Some(PRE_INSTALL_PROVIDER_NAME.into()),
        )
    } else if live_has_content {
        (CliConfigMode::External, None, Some("自定义配置".into()))
    } else if !has_original_config && providers.is_empty() {
        (CliConfigMode::TokenMatrix, None, None)
    } else {
        (CliConfigMode::External, None, Some("默认配置".into()))
    };

    CliConfigState {
        has_original_config,
        mode,
        active_provider_id,
        active_provider_name,
        providers,
    }
}

pub(crate) fn contains_ccswitch_local_proxy_url(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("127.0.0.1:15721") || lower.contains("localhost:15721")
}

fn contains_proxy_placeholder(raw: &str) -> bool {
    raw.to_ascii_uppercase().contains(PROXY_PLACEHOLDER) || contains_ccswitch_local_proxy_url(raw)
}

fn json_str_is_proxy(val: Option<&Value>) -> bool {
    val.and_then(Value::as_str)
        .is_some_and(contains_proxy_placeholder)
}

/// 检查三大客户端 Live 配置与 `~/.cc-switch/cc-switch.db` 是否存在 CC Switch 本地代理接管占位符 (`PROXY_MANAGED` 或 `127.0.0.1:15721`)。
pub fn inspect_proxy_managed_state(home_dir: &Path) -> ProxyManagedState {
    let mut state = ProxyManagedState::default();
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);

    let claude_path = cfg_dirs.claude_dir.join("settings.json");
    if let Ok(raw) = fs::read_to_string(&claude_path) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            let env = doc.get("env");
            state.claude_placeholder = json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_AUTH_TOKEN")))
                || json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_API_KEY")))
                || json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_BASE_URL")));
        }
    }

    let codex_dir = &cfg_dirs.codex_dir;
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

    let agy_path = cfg_dirs.agy_config_dir.join("config.json");
    if let Ok(raw) = fs::read_to_string(&agy_path) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            state.agy_placeholder =
                json_str_is_proxy(doc.get("gateway").and_then(|g| g.get("apiKey")))
                    || json_str_is_proxy(doc.get("gateway").and_then(|g| g.get("url")));
        }
    }

    let grok_path = cfg_dirs.grok_dir.join("config.toml");
    if let Ok(raw) = fs::read_to_string(&grok_path) {
        if contains_proxy_placeholder(&raw) {
            state.grok_placeholder = true;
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
    read_json_object(&home_dir.join(".cc-switch/settings.json"))?;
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
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);

    // 改写 Live 配置前捕获用户原本使用的第三方配置，若 CC Switch 数据库中尚无旧配置卡片则一并入库以便随时切回
    let mut prior_live = capture_prior_live_configs(&cfg_dirs, &gateway_root);

    if selection.claude_model.is_some() {
        Native::remember_fresh(home_dir, &cfg_dirs, ComponentId::Claude, &backup_dir)?;
        write_claude_live(
            &cfg_dirs.claude_dir,
            &backup_dir,
            api_key,
            &selection.claude_tiers,
            &selection.claude_catalog,
            selection.claude_gateway_discovery_enabled,
            &gateway_root,
        )?;
    }
    if let Some(model) = &selection.codex_model {
        write_codex_live(
            &cfg_dirs.codex_dir,
            &backup_dir,
            api_key,
            model,
            &selection.codex_models,
            &gateway_v1,
            selection.codex_remote_catalog_url.as_deref(),
        )?;
        prior_live.codex_alternate = codex::uses_alternate(&cfg_dirs.codex_dir);
    }
    if let Some(model) = &selection.agy_model {
        Native::remember_fresh(home_dir, &cfg_dirs, ComponentId::Agy, &backup_dir)?;
        write_agy_live(
            home_dir,
            &cfg_dirs.agy_config_dir,
            &backup_dir,
            api_key,
            model,
            &gateway_root,
        )?;
    }
    if let Some(model) = &selection.grok_model {
        Native::remember_fresh(home_dir, &cfg_dirs, ComponentId::Grok, &backup_dir)?;
        write_grok_live(
            &cfg_dirs.grok_dir,
            &backup_dir,
            api_key,
            model,
            &gateway_v1,
        )?;
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let settings_path = home_dir.join(".cc-switch").join("settings.json");
    let mut updated_db = false;
    let mut cleaned_legacy_codex_providers = 0usize;
    if db_path.is_file() {
        cleaned_legacy_codex_providers = sync_existing_ccswitch_db(
            &db_path,
            api_key,
            selection,
            &gateway_root,
            &gateway_v1,
            cleaning_orphan_proxy,
            &prior_live,
        )?;
        updated_db = true;
    }
    if updated_db || settings_path.is_file() {
        sync_ccswitch_settings_json(&settings_path, &backup_dir, selection)?;
    }

    Ok(SeedSummary {
        cleaned_orphan_proxy: cleaning_orphan_proxy,
        updated_db,
        ccswitch_was_running: ccswitch_running,
        cleaned_legacy_codex_providers,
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

    let ccswitch_settings_path = home_dir.join(".cc-switch").join("settings.json");
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    let pairs = [
        ("claude-settings.json", cfg_dirs.claude_dir.join("settings.json")),
        (
            "claude-settings.local.json",
            cfg_dirs.claude_dir.join("settings.local.json"),
        ),
        ("codex-config.toml", cfg_dirs.codex_dir.join("config.toml")),
        (
            "codex-model-catalog.json",
            cfg_dirs.codex_dir.join(CODEX_MODEL_CATALOG_FILE),
        ),
        (
            "agy-config.json",
            cfg_dirs.agy_config_dir.join("config.json"),
        ),
        (
            "agy-cli-settings.json",
            home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json"),
        ),
        ("grok-config.toml", cfg_dirs.grok_dir.join("config.toml")),
        ("cc-switch-settings.json", ccswitch_settings_path.clone()),
    ];

    let gw_lower = effective_gateway_root().to_ascii_lowercase();
    for cli_id in ComponentId::CLIS {
        let _ = snapshot_live_tm_files_for_cli(home_dir, &cfg_dirs, &backup_dir, cli_id, &gw_lower);
    }

    let mut restored_count = 0usize;
    let mut restored_ccswitch_settings = false;
    // 只有会话和本地偏好时没有供应商备份可还原。仅移除属于本站的字段。
    let mut native_labels = Vec::new();
    for id in [ComponentId::Claude, ComponentId::Agy, ComponentId::Grok] {
        if let Some(entry) = Native::candidate(home_dir, &cfg_dirs, id, &backup_dir)
            .or_else(|| Native::for_client(&cfg_dirs, id).filter(|entry| {
                !backup_dir.join(format!("{}.orig", entry.label)).exists()
            }))
        {
            if entry.remove_managed(&gw_lower)? {
                restored_count += 1;
            }
            native_labels.push(entry.label);
        }
    }
    for (label, live_path) in &pairs {
        if native_labels.contains(label) { continue; }
        let orig_path = backup_dir.join(format!("{label}.orig"));
        if orig_path.is_file() {
            let bytes = fs::read(&orig_path)
                .map_err(|e| format!("读取备份文件 {} 失败: {e}", orig_path.display()))?;
            if *label == "codex-config.toml" {
                let raw = std::str::from_utf8(&bytes).map_err(|_| "无法读取原 Codex 配置".to_owned())?;
                codex::write_card(&cfg_dirs.codex_dir, raw)?;
            } else {
                atomic_write_bytes(live_path, &bytes)?;
            }
            restored_count += 1;
            if *label == "cc-switch-settings.json" {
                restored_ccswitch_settings = true;
            }
        }
    }

    // 若用户安装前无 config.toml（仅有 auth.json），还原时清理 Token Matrix 写入的 config.toml；
    // 新版安装器绝不修改或创建 auth.json，因此此处严禁删除用户原有的 auth.json（避免误删 ChatGPT OAuth 凭据）。
    let codex_cfg_orig = backup_dir.join("codex-config.toml.orig");
    let codex_live_cfg = cfg_dirs.codex_dir.join("config.toml");
    if !codex_cfg_orig.is_file() && codex_live_cfg.is_file() {
        let raw = fs::read_to_string(&codex_live_cfg).unwrap_or_default();
        if is_codex_toml_token_matrix(&raw, &gw_lower) {
            codex::write_card(&cfg_dirs.codex_dir, "")?;
        }
    }

    let agy_cfg_orig = backup_dir.join("agy-config.json.orig");
    let agy_cli_orig = backup_dir.join("agy-cli-settings.json.orig");
    let agy_live_cfg = cfg_dirs.agy_config_dir.join("config.json");
    if !agy_cfg_orig.is_file() && agy_cli_orig.is_file() && agy_live_cfg.is_file() {
        let raw = fs::read_to_string(&agy_live_cfg).unwrap_or_default();
        if is_agy_json_token_matrix(&raw, &gw_lower) {
            let _ = fs::remove_file(&agy_live_cfg);
        }
    }

    // 清理安装器生成且原本不存在的 Codex 自定义模型目录文件
    let catalog_orig = backup_dir.join("codex-model-catalog.json.orig");
    let managed_catalog = cfg_dirs.codex_dir.join(CODEX_MODEL_CATALOG_FILE);
    if !catalog_orig.is_file() && managed_catalog.is_file() {
        let _ = fs::remove_file(&managed_catalog);
    }

    // 若用户安装前无 ~/.grok/config.toml，还原时仅剥离 Token Matrix 写入的模型段落（无其他段落则删除文件）
    let grok_cfg_orig = backup_dir.join("grok-config.toml.orig");
    let grok_live_cfg = cfg_dirs.grok_dir.join("config.toml");
    if !grok_cfg_orig.is_file() && grok_live_cfg.is_file() {
        let raw = fs::read_to_string(&grok_live_cfg).unwrap_or_default();
        if is_grok_toml_token_matrix(&raw, &gw_lower) {
            let stripped = strip_tm_grok_sections(&raw, &gw_lower);
            if stripped.trim().is_empty() {
                let _ = fs::remove_file(&grok_live_cfg);
            } else {
                let _ = atomic_write_bytes(&grok_live_cfg, stripped.as_bytes());
            }
        }
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let mut restored_claude_id: Option<String> = None;
    let mut restored_codex_id: Option<String> = None;
    let mut restored_agy_id: Option<String> = None;
    let mut restored_grok_id: Option<String> = None;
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
                for app_type in ["claude", "codex", "agy", "gemini", "grokbuild"] {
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
                               ORDER BY CASE WHEN id = ?2 THEN 0 ELSE 1 END ASC,
                                        created_at DESC
                               LIMIT 1
                             )",
                            params![app_type, PRE_INSTALL_PROVIDER_ID],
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
                    restored_claude_id = conn
                        .query_row(
                            "SELECT id FROM providers WHERE app_type = 'claude' AND is_current = 1 LIMIT 1",
                            [],
                            |r| r.get(0),
                        )
                        .ok();
                    restored_codex_id = conn
                        .query_row(
                            "SELECT id FROM providers WHERE app_type = 'codex' AND is_current = 1 LIMIT 1",
                            [],
                            |r| r.get(0),
                        )
                        .ok();
                    restored_agy_id = conn
                        .query_row(
                            "SELECT id FROM providers WHERE app_type = 'agy' AND is_current = 1 LIMIT 1",
                            [],
                            |r| r.get(0),
                        )
                        .ok();
                    restored_grok_id = conn
                        .query_row(
                            "SELECT id FROM providers WHERE app_type = 'grokbuild' AND is_current = 1 LIMIT 1",
                            [],
                            |r| r.get(0),
                        )
                        .ok();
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

    // 若原先无 settings.json 备份，则在 DB 恢复后将 settings.json 中指向 token-matrix 的指针同步切回
    if !restored_ccswitch_settings && ccswitch_settings_path.is_file() {
        let _ = revert_ccswitch_settings_pointers(
            &ccswitch_settings_path,
            restored_claude_id.as_deref(),
            restored_codex_id.as_deref(),
            restored_agy_id.as_deref(),
            restored_grok_id.as_deref(),
        );
    }

    // 移除自动注册的 tm-media MCP 条目，保留用户全部自有 MCP 服务
    super::tm_media::remove_tm_media_mcp_configs(home_dir, &ComponentId::CLIS);

    Ok(restored_count)
}

/// 卸载单个 CLI 时清理或还原其对应的配置与 CC Switch 供应商记录，绝不影响其余已安装的 CLI。
pub fn cleanup_cli_config(
    home_dir: &Path,
    id: ComponentId,
) -> Result<CliConfigCleanupSummary, String> {
    let ccswitch_running =
        crate::installer::desktop::is_desktop_process_running(ComponentId::Ccswitch);
    cleanup_cli_config_with_state(home_dir, id, ccswitch_running)
}

pub fn cleanup_cli_config_with_state(
    home_dir: &Path,
    id: ComponentId,
    ccswitch_running: bool,
) -> Result<CliConfigCleanupSummary, String> {
    if !id.is_cli() {
        return Err("仅支持清理命令行工具配置".into());
    }
    let _ = ensure_ccswitch_safe_for_sync(home_dir, ccswitch_running)?;
    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    let gateway_root = effective_gateway_root();
    let gw_lower = gateway_root.to_ascii_lowercase();
    let mut summary = CliConfigCleanupSummary::default();

    match id {
        ComponentId::Codex => {
            let codex_dir = &cfg_dirs.codex_dir;
            let cfg_path = codex_dir.join("config.toml");
            let catalog_path = codex_dir.join(CODEX_MODEL_CATALOG_FILE);

            let cfg_orig = backup_dir.join("codex-config.toml.orig");
            let catalog_orig = backup_dir.join("codex-model-catalog.json.orig");

            let was_tm_config = fs::read_to_string(&cfg_path)
                .map(|raw| is_codex_toml_token_matrix(&raw, &gw_lower))
                .unwrap_or(false);

            if cfg_orig.is_file() {
                let bytes = fs::read(&cfg_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", cfg_orig.display()))?;
                let raw = std::str::from_utf8(&bytes).map_err(|_| "无法读取原 Codex 配置".to_owned())?;
                codex::write_card(codex_dir, raw)?;
                summary.restored_backup = true;
            } else if was_tm_config && cfg_path.is_file() {
                codex::write_card(codex_dir, "")?;
                summary.cleaned_live = true;
            }

            if catalog_orig.is_file() {
                let bytes = fs::read(&catalog_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", catalog_orig.display()))?;
                atomic_write_bytes(&catalog_path, &bytes)?;
                summary.restored_backup = true;
            } else if catalog_path.is_file() {
                let _ = fs::remove_file(&catalog_path);
                summary.cleaned_live = true;
            }
        }
        ComponentId::Claude => {
            let local_settings_path = cfg_dirs.claude_dir.join("settings.local.json");
            let local_orig_path = backup_dir.join("claude-settings.local.json.orig");
            if local_orig_path.is_file() {
                let bytes = fs::read(&local_orig_path)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", local_orig_path.display()))?;
                atomic_write_bytes(&local_settings_path, &bytes)?;
                summary.restored_backup = true;
            }
            let settings_path = cfg_dirs.claude_dir.join("settings.json");
            let orig_path = backup_dir.join("claude-settings.json.orig");
            if orig_path.is_file() {
                let bytes = fs::read(&orig_path)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", orig_path.display()))?;
                atomic_write_bytes(&settings_path, &bytes)?;
                summary.restored_backup = true;
            } else if settings_path.is_file() {

                if let Ok(raw) = fs::read_to_string(&settings_path) {
                    if let Ok(mut doc) = serde_json::from_str::<Value>(&raw) {
                        let points_to_tm = doc
                            .get("env")
                            .and_then(|e| e.get("ANTHROPIC_BASE_URL"))
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.to_ascii_lowercase().contains(&gw_lower));
                        if points_to_tm {
                            if let Some(root) = doc.as_object_mut() {
                                if let Some(env_map) =
                                    root.get_mut("env").and_then(Value::as_object_mut)
                                {
                                    for k in [
                                        "ANTHROPIC_AUTH_TOKEN",
                                        "ANTHROPIC_BASE_URL",
                                        "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
                                        "ANTHROPIC_MODEL",
                                        "ANTHROPIC_DEFAULT_OPUS_MODEL",
                                        "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
                                        "ANTHROPIC_DEFAULT_SONNET_MODEL",
                                        "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
                                        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                                        "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
                                        "ANTHROPIC_DEFAULT_FABLE_MODEL",
                                        "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
                                        "ANTHROPIC_SMALL_FAST_MODEL",
                                    ] {
                                        env_map.remove(k);
                                    }
                                    if env_map.is_empty() {
                                        root.remove("env");
                                    }
                                }
                                if root.is_empty() {
                                    let _ = fs::remove_file(&settings_path);
                                } else if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
                                    atomic_write_bytes(&settings_path, &bytes)?;
                                }
                                summary.cleaned_live = true;
                            }
                        }
                    }
                }
            }
        }
        ComponentId::Agy => {
            let agy_path = cfg_dirs.agy_config_dir.join("config.json");
            let agy_orig = backup_dir.join("agy-config.json.orig");
            if agy_orig.is_file() {
                let bytes = fs::read(&agy_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", agy_orig.display()))?;
                atomic_write_bytes(&agy_path, &bytes)?;
                summary.restored_backup = true;
            } else if agy_path.is_file() {
                if let Ok(raw) = fs::read_to_string(&agy_path) {
                    if let Ok(mut doc) =
                        serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                    {
                        let points_to_tm = doc
                            .get("gateway")
                            .and_then(|g| g.get("url"))
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.to_ascii_lowercase().contains(&gw_lower));
                        if points_to_tm {
                            if let Some(root) = doc.as_object_mut() {
                                root.remove("gateway");
                                if root.is_empty() {
                                    let _ = fs::remove_file(&agy_path);
                                } else if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
                                    atomic_write_bytes(&agy_path, &bytes)?;
                                }
                                summary.cleaned_live = true;
                            }
                        }
                    }
                }
            }

            let agy_cli_settings = home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            let agy_cli_orig = backup_dir.join("agy-cli-settings.json.orig");
            if agy_cli_orig.is_file() {
                let bytes = fs::read(&agy_cli_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", agy_cli_orig.display()))?;
                atomic_write_bytes(&agy_cli_settings, &bytes)?;
                summary.restored_backup = true;
            }
        }
        ComponentId::Grok => {
            let grok_path = cfg_dirs.grok_dir.join("config.toml");
            let grok_orig = backup_dir.join("grok-config.toml.orig");
            if grok_orig.is_file() {
                let bytes = fs::read(&grok_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", grok_orig.display()))?;
                atomic_write_bytes(&grok_path, &bytes)?;
                summary.restored_backup = true;
            } else if grok_path.is_file() {
                if let Ok(raw) = fs::read_to_string(&grok_path) {
                    if is_grok_toml_token_matrix(&raw, &gw_lower) {
                        let stripped = strip_tm_grok_sections(&raw, &gw_lower);
                        if stripped.trim().is_empty() {
                            let _ = fs::remove_file(&grok_path);
                        } else {
                            atomic_write_bytes(&grok_path, stripped.as_bytes())?;
                        }
                        summary.cleaned_live = true;
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    clear_cached_tm_snapshots_for_cli(&backup_dir, id);

    let app_type = app_type_for_cli(id).expect("CLI component must declare ccswitch_app_type");
    if let Some(entry) = Native::for_client(&cfg_dirs, id) {
        let _ = fs::remove_file(entry.fresh_marker(&backup_dir));
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let mut fallback_provider_id: Option<String> = None;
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
            conn.execute_batch("SAVEPOINT matrix_setup_cli_uninstall;")
                .map_err(|e| format!("开启数据库清理事务失败: {e}"))?;
            let tx_res = (|| -> Result<usize, rusqlite::Error> {
                let deleted = conn.execute(
                    "DELETE FROM providers WHERE id = ?1 AND app_type = ?2",
                    params![PROVIDER_ID, app_type],
                )?;
                let has_endpoints: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_endpoints')",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(false);
                if has_endpoints {
                    let _ = conn.execute(
                        "DELETE FROM provider_endpoints WHERE provider_id = ?1 AND app_type = ?2",
                        params![PROVIDER_ID, app_type],
                    );
                }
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
                           ORDER BY CASE WHEN id = ?2 THEN 0 ELSE 1 END ASC,
                                    created_at DESC
                           LIMIT 1
                         )",
                        params![app_type, PRE_INSTALL_PROVIDER_ID],
                    )?;
                }
                Ok(deleted)
            })();
            match tx_res {
                Ok(deleted) => {
                    let _ = conn.execute_batch("RELEASE SAVEPOINT matrix_setup_cli_uninstall;");
                    if deleted > 0 {
                        summary.updated_db = true;
                    }
                    fallback_provider_id = conn
                        .query_row(
                            "SELECT id FROM providers WHERE app_type = ?1 AND is_current = 1 LIMIT 1",
                            params![app_type],
                            |r| r.get(0),
                        )
                        .ok();
                }
                Err(err) => {
                    let _ = conn.execute_batch(
                        "ROLLBACK TO SAVEPOINT matrix_setup_cli_uninstall; RELEASE SAVEPOINT matrix_setup_cli_uninstall;",
                    );
                    return Err(format!("清理 CC Switch 数据库供应商失败: {err}"));
                }
            }
        }
    }

    let ccswitch_settings_path = home_dir.join(".cc-switch").join("settings.json");
    if ccswitch_settings_path.is_file() {
        if let Some(pointer_field) = settings_pointer_for_cli(id) {
            let _ = revert_single_ccswitch_settings_pointer(
                &ccswitch_settings_path,
                pointer_field,
                fallback_provider_id.as_deref(),
            );
        }
    }

    Ok(summary)
}

/// 兼容旧调用：无指定目标时在 Token Matrix 与原配置之间一键切换。
pub fn switch_cli_config(
    home_dir: &Path,
    id: ComponentId,
    fallback_seed: Option<(&str, &AgentSelection)>,
) -> Result<CliConfigMode, String> {
    let ccswitch_running =
        crate::installer::desktop::is_desktop_process_running(ComponentId::Ccswitch);
    switch_cli_provider_with_state(home_dir, id, None, fallback_seed, ccswitch_running)
        .map(|o| o.mode)
}

#[cfg(test)]
pub fn switch_cli_config_with_state(
    home_dir: &Path,
    id: ComponentId,
    fallback_seed: Option<(&str, &AgentSelection)>,
    ccswitch_running: bool,
) -> Result<CliConfigMode, String> {
    switch_cli_provider_with_state(home_dir, id, None, fallback_seed, ccswitch_running)
        .map(|o| o.mode)
}

/// 统一切换指定 CLI 的生效供应商（以 CC Switch 数据库为单一真相源，同步落盘 Live 文件、`is_current` 与 `settings.json` 指针）。
pub fn switch_cli_provider(
    home_dir: &Path,
    id: ComponentId,
    target_provider_id: Option<&str>,
    fallback_seed: Option<(&str, &AgentSelection)>,
) -> Result<CliSwitchOutcome, String> {
    let ccswitch_running =
        crate::installer::desktop::is_desktop_process_running(ComponentId::Ccswitch);
    switch_cli_provider_with_state(
        home_dir,
        id,
        target_provider_id,
        fallback_seed,
        ccswitch_running,
    )
}

pub fn switch_cli_provider_with_state(
    home_dir: &Path,
    id: ComponentId,
    target_provider_id: Option<&str>,
    fallback_seed: Option<(&str, &AgentSelection)>,
    ccswitch_running: bool,
) -> Result<CliSwitchOutcome, String> {
    switch_for_account(home_dir, id, target_provider_id, fallback_seed, ccswitch_running, None)
}

pub(super) fn switch_for_account(
    home_dir: &Path,
    id: ComponentId,
    target_provider_id: Option<&str>,
    fallback_seed: Option<(&str, &AgentSelection)>,
    ccswitch_running: bool,
    account_key: Option<&str>,
) -> Result<CliSwitchOutcome, String> {
    let Some(app_type) = app_type_for_cli(id) else {
        return Err("仅支持切换命令行工具的配置".into());
    };
    let Some(pointer_field) = settings_pointer_for_cli(id) else {
        return Err("仅支持切换命令行工具的配置".into());
    };
    let _ = ensure_ccswitch_safe_for_sync(home_dir, ccswitch_running)?;
    let state = inspect_cli_config_state(home_dir, id);

    let resolved_target = match target_provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid) => pid.to_owned(),
        None => {
            if !state.has_original_config {
                return Err(format!("未检测到 {} 可切换的其他配置", id.title()));
            }
            if state.mode == CliConfigMode::TokenMatrix {
                state
                    .providers
                    .iter()
                    .find(|p| p.is_original)
                    .or_else(|| state.providers.iter().find(|p| !p.is_token_matrix))
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| PRE_INSTALL_PROVIDER_ID.into())
            } else {
                state
                    .providers
                    .iter()
                    .find(|p| p.id == PROVIDER_ID)
                    .or_else(|| state.providers.iter().find(|p| p.is_token_matrix))
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| PROVIDER_ID.into())
            }
        }
    };

    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    let gateway_root = effective_gateway_root();
    let gateway_v1 = effective_gateway_openai_v1();
    let gw_lower = gateway_root.to_ascii_lowercase();
    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let ccswitch_settings_path = home_dir.join(".cc-switch").join("settings.json");

    // 若当前 Live 处于 Token Matrix 态，先缓存 .tm 快照以便无 CC Switch DB 场景可离线切回
    if state.mode == CliConfigMode::TokenMatrix {
        snapshot_live_tm_files_for_cli(home_dir, &cfg_dirs, &backup_dir, id, &gw_lower)?;
    }

    // 查出 CC Switch DB 中的目标记录（若存在）
    let db_target_row = read_ccswitch_provider_row(&db_path, app_type, &resolved_target);
    let managed_target = resolved_target == PROVIDER_ID
        || state.providers.iter().any(|p| p.id == resolved_target && p.is_token_matrix);
    if managed_target && (resolved_target != PROVIDER_ID || fallback_seed.is_none()) {
        if let Some(expected) = account_key {
            native::verify_cached_identity(
                id, db_target_row.as_ref().map(|(_, raw)| raw.as_str()), &backup_dir, expected, &gw_lower,
            )?;
        }
    }

    // 仅用户显式选择时切回原生 ChatGPT。绝不搜索、改写或重放会话。
    if id == ComponentId::Codex && resolved_target == codex::CHATGPT_CARD && db_target_row.is_none() {
        if !state.providers.iter().any(|p| p.id == codex::CHATGPT_CARD) {
            return Err("未找到可用的 ChatGPT 官方登录，请在 Codex 中重新登录".into());
        }
        if state.mode == CliConfigMode::External {
            snapshot_before_restore_live(&cfg_dirs, &backup_dir, id)?;
        }
        if db_path.is_file() {
            let conn = Connection::open(&db_path).map_err(|_| "无法打开 CC Switch 数据库".to_owned())?;
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config, website_url, created_at, meta, is_current, in_failover_queue)
                 VALUES (?1, 'codex', 'ChatGPT 官方', ?2, '', 0, '{}', 0, 0)",
                params![codex::CHATGPT_CARD, json!({"auth": {}, "config": ""}).to_string()],
            ).map_err(|_| "无法保存 ChatGPT 官方入口".to_owned())?;
        }
        codex::write_card(&cfg_dirs.codex_dir, "")?;
        if db_path.is_file() {
            activate_ccswitch_provider_in_db(&db_path, app_type, Some(&resolved_target), false)?;
            set_single_ccswitch_settings_pointer(&ccswitch_settings_path, &backup_dir, pointer_field, &resolved_target)?;
        }
        return Ok(CliSwitchOutcome {
            mode: CliConfigMode::External,
            provider_id: resolved_target,
            provider_name: "ChatGPT 官方".into(),
        });
    }

    if resolved_target == PRE_INSTALL_PROVIDER_ID {
        if Native::candidate(home_dir, &cfg_dirs, id, &backup_dir).is_some()
            && !state.providers.iter().any(|p| p.is_original)
        {
            return Err("请先从当前供应商切回受管配置，再切换至官方".into());
        }
        if !state.has_original_config && db_target_row.is_none() {
            return Err(format!("未检测到 {} 安装前的原有配置备份", id.title()));
        }
        // 保护性保留覆盖前的外来自定义 Live 配置，避免手滑覆盖用户近期改动
        if state.mode == CliConfigMode::External {
            snapshot_before_restore_live(&cfg_dirs, &backup_dir, id)?;
        }

        // 旧版有些机器仅将中转配置保存在数据库，当前存在官方登录文件不能覆盖这一来源。
        let card_only = id == ComponentId::Codex
            && !backup_dir.join("codex-config.toml.orig").exists()
            && db_target_row.is_some();
        let native = Native::candidate(home_dir, &cfg_dirs, id, &backup_dir).filter(|entry| {
            state.providers.iter().any(|p| p.is_original && p.name == entry.name)
                && db_target_row.as_ref().is_none_or(|(name, raw)| name == entry.name && raw.trim() == "{}")
        });
        let restored_from_orig = if let Some(entry) = &native {
            entry.ensure_card(&db_path, app_type)?;
            if !entry.remove_managed(&gw_lower)? && !entry.is_default(&entry.live) {
                return Err("当前供应商配置已更改，请确认原服务商后再切换".into());
            }
            true
        } else {
            !card_only && restore_orig_files_for_cli(home_dir, &cfg_dirs, &backup_dir, id)?
        };
        if !restored_from_orig {
            if let Some((_, ref settings_cfg)) = db_target_row {
                apply_ccswitch_provider_settings_to_live(
                    home_dir,
                    &cfg_dirs,
                    &backup_dir,
                    id,
                    settings_cfg,
                )?;
            } else {
                return Err(format!("未找到 {} 的安装前原配置备份", id.title()));
            }
        }

        let active_id = activate_ccswitch_provider_in_db(
            &db_path,
            app_type,
            Some(PRE_INSTALL_PROVIDER_ID),
            native.is_none() && id != ComponentId::Codex,
        )?;
        let ptr_id = active_id.as_deref().unwrap_or(PRE_INSTALL_PROVIDER_ID);
        if ccswitch_settings_path.is_file() {
            set_single_ccswitch_settings_pointer(
                &ccswitch_settings_path,
                &backup_dir,
                pointer_field,
                ptr_id,
            )?;
        }

        let after = inspect_cli_config_state(home_dir, id);
        if after.mode == CliConfigMode::TokenMatrix {
            return Err(format!(
                "切换 {} 至安装前原配置后复核失败：磁盘 Live 配置仍指向 Token Matrix，请检查配置目录是否残留受管配置",
                id.title()
            ));
        }

        let name = native.map(|entry| entry.name.to_owned())
            .or_else(|| db_target_row.map(|(n, _)| n))
            .unwrap_or_else(|| PRE_INSTALL_PROVIDER_NAME.into());
        return Ok(CliSwitchOutcome {
            mode: after.mode,
            provider_id: ptr_id.to_owned(),
            provider_name: name,
        });
    }

    if resolved_target == PROVIDER_ID {
        let mut applied_live = false;
        if let Some((api_key, selection)) = fallback_seed {
            match id {
                ComponentId::Codex => {
                    let model = selection
                        .codex_model
                        .as_deref()
                        .unwrap_or("gpt-5.2-codex");
                    write_codex_live(
                        &cfg_dirs.codex_dir,
                        &backup_dir,
                        api_key,
                        model,
                        &selection.codex_models,
                        &gateway_v1,
                        selection.codex_remote_catalog_url.as_deref(),
                    )?;
                    applied_live = true;
                }
                ComponentId::Claude => {
                    write_claude_live(
                        &cfg_dirs.claude_dir,
                        &backup_dir,
                        api_key,
                        &selection.claude_tiers,
                        &selection.claude_catalog,
                        selection.claude_gateway_discovery_enabled,
                        &gateway_root,
                    )?;
                    applied_live = true;
                }
                ComponentId::Agy => {
                    let model = selection
                        .agy_model
                        .as_deref()
                        .unwrap_or("gemini-2.5-pro");
                    write_agy_live(
                        home_dir,
                        &cfg_dirs.agy_config_dir,
                        &backup_dir,
                        api_key,
                        model,
                        &gateway_root,
                    )?;
                    applied_live = true;
                }
                ComponentId::Grok => {
                    let model = selection.grok_model.as_deref().unwrap_or("grok-4.7");
                    write_grok_live(
                        &cfg_dirs.grok_dir,
                        &backup_dir,
                        api_key,
                        model,
                        &gateway_v1,
                    )?;
                    applied_live = true;
                }
                _ => unreachable!(),
            }
        } else if let Some((_, ref settings_cfg)) = db_target_row {
            apply_ccswitch_provider_settings_to_live(
                home_dir,
                &cfg_dirs,
                &backup_dir,
                id,
                settings_cfg,
            )?;
            applied_live = true;
        }

        if !applied_live {
            let restored =
                restore_tm_snapshot_for_cli(home_dir, &cfg_dirs, &backup_dir, id, &gateway_v1)?;
            if !restored {
                return Err(
                    "未找到已缓存的 Token Matrix 配置，请先登录账号并执行一次安装".into(),
                );
            }
        }

        let mut updated_db = false;
        if db_path.is_file() {
            if let Some((api_key, selection)) = fallback_seed {
                let single_sel = single_cli_selection(id, selection);
                sync_existing_ccswitch_db(
                    &db_path,
                    api_key,
                    &single_sel,
                    &gateway_root,
                    &gateway_v1,
                    false,
                    &PriorLiveConfigs {
                        codex_alternate: id == ComponentId::Codex && codex::uses_alternate(&cfg_dirs.codex_dir),
                        ..Default::default()
                    },
                )?;
                updated_db = true;
            } else if db_target_row.is_some() {
                let _ = activate_ccswitch_provider_in_db(&db_path, app_type, Some(PROVIDER_ID), false)?;
                updated_db = true;
            }
        }
        if updated_db || ccswitch_settings_path.is_file() {
            set_single_ccswitch_settings_pointer(
                &ccswitch_settings_path,
                &backup_dir,
                pointer_field,
                PROVIDER_ID,
            )?;
        }

        let after = inspect_cli_config_state(home_dir, id);
        if after.mode != CliConfigMode::TokenMatrix {
            return Err(format!(
                "切换 {} 至 Token Matrix 后复核失败：磁盘 Live 配置未生效，请重新执行安装或检查配置权限",
                id.title()
            ));
        }

        return Ok(CliSwitchOutcome {
            mode: CliConfigMode::TokenMatrix,
            provider_id: PROVIDER_ID.into(),
            provider_name: PROVIDER_NAME.into(),
        });
    }

    // 切换至 CC Switch 数据库中的任意第三方/自定义供应商卡片
    let Some((provider_name, settings_cfg)) = db_target_row else {
        return Err(format!(
            "在 CC Switch 中未找到目标供应商 `{resolved_target}`"
        ));
    };
    if state.mode == CliConfigMode::External {
        snapshot_before_restore_live(&cfg_dirs, &backup_dir, id)?;
    }
    apply_ccswitch_provider_settings_to_live(
        home_dir,
        &cfg_dirs,
        &backup_dir,
        id,
        &settings_cfg,
    )?;
    let _ = activate_ccswitch_provider_in_db(&db_path, app_type, Some(&resolved_target), false)?;
    if ccswitch_settings_path.is_file() {
        set_single_ccswitch_settings_pointer(
            &ccswitch_settings_path,
            &backup_dir,
            pointer_field,
            &resolved_target,
        )?;
    }

    let is_tm = provider_settings_points_to_tm(app_type, &settings_cfg, &gw_lower);
    let after = inspect_cli_config_state(home_dir, id);
    if !is_tm && after.mode == CliConfigMode::TokenMatrix {
        return Err(format!(
            "切换 {} 至「{provider_name}」后复核失败：磁盘 Live 配置仍残留 Token Matrix 路由（请检查配置目录是否被锁定或存在外部覆写）",
            id.title()
        ));
    }
    let mode = if is_tm {
        CliConfigMode::TokenMatrix
    } else {
        after.mode
    };
    Ok(CliSwitchOutcome {
        mode,
        provider_id: resolved_target,
        provider_name,
    })
}

fn single_cli_selection(id: ComponentId, selection: &AgentSelection) -> AgentSelection {
    match id {
        ComponentId::Codex => AgentSelection {
            codex_model: Some(
                selection
                    .codex_model
                    .clone()
                    .unwrap_or_else(|| "gpt-5.2-codex".into()),
            ),
            codex_models: selection.codex_models.clone(),
            codex_remote_catalog_url: selection.codex_remote_catalog_url.clone(),
            claude_model: None,
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: None,
        },
        ComponentId::Claude => AgentSelection {
            codex_model: None,
            codex_models: Vec::new(),
            codex_remote_catalog_url: None,
            claude_model: Some(
                selection
                    .claude_model
                    .clone()
                    .unwrap_or_else(|| "claude-sonnet-4-5".into()),
            ),
            claude_tiers: selection.claude_tiers.clone(),
            claude_catalog: selection.claude_catalog.clone(),
            claude_gateway_discovery_enabled: selection.claude_gateway_discovery_enabled,
            agy_model: None,
            grok_model: None,
        },
        ComponentId::Agy => AgentSelection {
            codex_model: None,
            codex_models: Vec::new(),
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: Some(
                selection
                    .agy_model
                    .clone()
                    .unwrap_or_else(|| "gemini-2.5-pro".into()),
            ),
            grok_model: None,
        },
        ComponentId::Grok => AgentSelection {
            codex_model: None,
            codex_models: Vec::new(),
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: Some(
                selection
                    .grok_model
                    .clone()
                    .unwrap_or_else(|| "grok-4.7".into()),
            ),
        },
        _ => AgentSelection::default(),
    }
}

fn read_ccswitch_provider_row(
    db_path: &Path,
    app_type: &str,
    provider_id: &str,
) -> Option<(String, String)> {
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(1500));
    conn.query_row(
        "SELECT name, settings_config FROM providers WHERE id = ?1 AND app_type = ?2 LIMIT 1",
        params![provider_id, app_type],
        |r| {
            let name: String = r.get(0)?;
            let cfg: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            Ok((name, cfg))
        },
    )
    .ok()
}

fn activate_ccswitch_provider_in_db(
    db_path: &Path,
    app_type: &str,
    target_id: Option<&str>,
    fallback_to_non_tm: bool,
) -> Result<Option<String>, String> {
    if !db_path.is_file() {
        return Ok(None);
    }
    let conn =
        Connection::open(db_path).map_err(|e| format!("连接 CC Switch 数据库失败: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("设置 SQLite 锁等待失败: {e}"))?;
    let has_providers: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='providers')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_providers {
        return Ok(None);
    }

    conn.execute_batch("SAVEPOINT matrix_setup_activate_provider;")
        .map_err(|e| format!("开启数据库切换事务失败: {e}"))?;
    let tx_res = (|| -> Result<Option<String>, rusqlite::Error> {
        let mut chosen: Option<String> = None;
        if let Some(tid) = target_id {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM providers WHERE id = ?1 AND app_type = ?2)",
                params![tid, app_type],
                |r| r.get(0),
            )?;
            if exists {
                conn.execute(
                    "UPDATE providers SET is_current = CASE WHEN id = ?2 THEN 1 ELSE 0 END
                     WHERE app_type = ?1",
                    params![app_type, tid],
                )?;
                chosen = Some(tid.to_owned());
            }
        }
        if chosen.is_none() && fallback_to_non_tm {
            conn.execute(
                "UPDATE providers SET is_current = 0 WHERE app_type = ?1",
                params![app_type],
            )?;
            conn.execute(
                "UPDATE providers SET is_current = 1
                 WHERE rowid = (
                   SELECT rowid FROM providers
                   WHERE app_type = ?1 AND id != ?2
                   ORDER BY CASE WHEN id = ?3 THEN 0 ELSE 1 END ASC, created_at DESC
                   LIMIT 1
                 )",
                params![app_type, PROVIDER_ID, PRE_INSTALL_PROVIDER_ID],
            )?;
            chosen = conn
                .query_row(
                    "SELECT id FROM providers WHERE app_type = ?1 AND is_current = 1 LIMIT 1",
                    params![app_type],
                    |r| r.get(0),
                )
                .ok();
        }
        Ok(chosen)
    })();

    match tx_res {
        Ok(selected) => {
            let _ = conn.execute_batch("RELEASE SAVEPOINT matrix_setup_activate_provider;");
            Ok(selected)
        }
        Err(err) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT matrix_setup_activate_provider; RELEASE SAVEPOINT matrix_setup_activate_provider;",
            );
            Err(format!("切换 CC Switch 数据库供应商失败: {err}"))
        }
    }
}

fn snapshot_before_restore_live(
    cfg_dirs: &CcSwitchConfigDirs,
    backup_dir: &Path,
    id: ComponentId,
) -> Result<(), String> {
    fs::create_dir_all(backup_dir).map_err(|e| format!("创建配置备份目录失败: {e}"))?;
    let pairs: Vec<(&str, PathBuf)> = match id {
        ComponentId::Codex => vec![("codex-config.toml", cfg_dirs.codex_dir.join("config.toml"))],
        ComponentId::Claude => vec![(
            "claude-settings.json",
            cfg_dirs.claude_dir.join("settings.json"),
        )],
        ComponentId::Agy => vec![(
            "agy-config.json",
            cfg_dirs.agy_config_dir.join("config.json"),
        )],
        ComponentId::Grok => vec![("grok-config.toml", cfg_dirs.grok_dir.join("config.toml"))],
        _ => Vec::new(),
    };
    for (label, src) in pairs {
        if src.is_file() {
            let bytes = fs::read(&src).map_err(|_| "无法备份切换前的配置".to_owned())?;
            atomic_write_bytes(&backup_dir.join(format!("{label}.before-restore.bak")), &bytes)?;
        }
    }
    Ok(())
}

fn restore_orig_files_for_cli(
    home_dir: &Path,
    cfg_dirs: &CcSwitchConfigDirs,
    backup_dir: &Path,
    id: ComponentId,
) -> Result<bool, String> {
    match id {
        ComponentId::Codex => {
            let codex_dir = &cfg_dirs.codex_dir;
            let auth_path = codex_dir.join("auth.json");
            let catalog_path = codex_dir.join(CODEX_MODEL_CATALOG_FILE);

            let cfg_orig = backup_dir.join("codex-config.toml.orig");
            let auth_orig = backup_dir.join("codex-auth.json.orig");
            let catalog_orig = backup_dir.join("codex-model-catalog.json.orig");
            if !cfg_orig.is_file() && !auth_orig.is_file() && !auth_path.is_file() {
                return Ok(false);
            }

            let original = read_optional_config(&cfg_orig)?;
            codex::write_card(codex_dir, &original)?;

            if catalog_orig.is_file() {
                let bytes = fs::read(&catalog_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", catalog_orig.display()))?;
                atomic_write_bytes(&catalog_path, &bytes)?;
            } else if catalog_path.is_file() {
                let _ = fs::remove_file(&catalog_path);
            }
            Ok(true)
        }
        ComponentId::Claude => {
            let settings_path = cfg_dirs.claude_dir.join("settings.json");
            let orig_path = backup_dir.join("claude-settings.json.orig");
            let local = backup_dir.join("claude-settings.local.json.orig");
            if orig_path.is_file() {
                let bytes = fs::read(&orig_path)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", orig_path.display()))?;
                atomic_write_bytes(&settings_path, &bytes)?;
            } else if local.is_file() {
                let entry = Native::for_client(cfg_dirs, id).unwrap();
                if !entry.remove_managed(&effective_gateway_root())? && !entry.is_default(&entry.live) {
                    return Err("当前 Claude 配置已更改，请核对供应商后再恢复本地配置".into());
                }
            } else {
                return Ok(false);
            }
            if local.is_file() {
                let bytes = fs::read(local).map_err(|_| "无法读取 Claude 本地原配置".to_owned())?;
                atomic_write_bytes(&cfg_dirs.claude_dir.join("settings.local.json"), &bytes)?;
            }
            Ok(true)
        }
        ComponentId::Agy => {
            let agy_path = cfg_dirs.agy_config_dir.join("config.json");
            let agy_orig = backup_dir.join("agy-config.json.orig");
            let agy_cli_settings = home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            let agy_cli_orig = backup_dir.join("agy-cli-settings.json.orig");
            if !agy_orig.is_file() && !agy_cli_orig.is_file() {
                return Ok(false);
            }
            if agy_orig.is_file() {
                let bytes = fs::read(&agy_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", agy_orig.display()))?;
                atomic_write_bytes(&agy_path, &bytes)?;
            } else if agy_path.is_file() {
                let _ = fs::remove_file(&agy_path);
            }
            if agy_cli_orig.is_file() {
                let bytes = fs::read(&agy_cli_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", agy_cli_orig.display()))?;
                atomic_write_bytes(&agy_cli_settings, &bytes)?;
            }
            Ok(true)
        }
        ComponentId::Grok => {
            let grok_path = cfg_dirs.grok_dir.join("config.toml");
            let orig_path = backup_dir.join("grok-config.toml.orig");
            if !orig_path.is_file() {
                return Ok(false);
            }
            let bytes = fs::read(&orig_path)
                .map_err(|e| format!("读取备份文件 {} 失败: {e}", orig_path.display()))?;
            atomic_write_bytes(&grok_path, &bytes)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// 校验并自愈 Codex `config.toml` 与磁盘静态 `model_catalog_json` 的多文件耦合不变量：
/// - 若卡片显式附带 `modelCatalog` 对象，优先原子落盘；
/// - 若 `config.toml` 声明了 `model_catalog_json = "<path>"` 但对应文件缺失或 JSON 非法，
///   自动依据 `model` 重建合法模型目录文件，彻底杜绝 `codex app-server` ENOENT 导致 Orca 报 "Codex couldn't start"；
/// - 若 `config.toml` 未声明 `model_catalog_json`，清理遗留的 `token-matrix-model-catalog.json`。
fn reconcile_codex_catalog_invariant(
    codex_dir: &Path,
    toml_str: &str,
    explicit_catalog: Option<&Value>,
) -> Result<(), String> {
    let default_catalog_path = codex_dir.join(CODEX_MODEL_CATALOG_FILE);
    if let Some(cat_val) = explicit_catalog.filter(|v| !v.is_null()) {
        let bytes = serde_json::to_vec_pretty(cat_val)
            .map_err(|e| format!("序列化 Codex 模型目录失败: {e}"))?;
        atomic_write_bytes(&default_catalog_path, &bytes)?;
        return Ok(());
    }

    let parsed = toml_str.parse::<DocumentMut>().ok();
    let catalog_ref = parsed
        .as_ref()
        .and_then(|d| d.get("model_catalog_json").and_then(|i| i.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(rel_ref) = catalog_ref {
        let ref_path = Path::new(rel_ref);
        let target_path = if ref_path.is_absolute() {
            ref_path.to_path_buf()
        } else {
            codex_dir.join(ref_path)
        };
        let valid_existing = fs::read_to_string(&target_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| {
                v.get("models")
                    .and_then(Value::as_array)
                    .map(|arr| !arr.is_empty())
            })
            .unwrap_or(false);
        if !valid_existing {
            let model = parsed
                .as_ref()
                .and_then(|d| d.get("model").and_then(|i| i.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("gpt-5.2-codex");
            let rebuilt = build_codex_model_catalog_json(model, &[]);
            let bytes = serde_json::to_vec_pretty(&rebuilt)
                .map_err(|e| format!("重建 Codex 模型目录失败: {e}"))?;
            atomic_write_bytes(&target_path, &bytes)?;
        }
    } else if default_catalog_path.is_file() {
        let _ = fs::remove_file(&default_catalog_path);
    }

    Ok(())
}

/// 若用户先前在 `~/.gemini/antigravity-cli/settings.json` 中显式配置了 `modelProvider`（如 gemini-api-key），
/// 会覆盖 `~/.gemini/config/config.json` 的 gateway 鉴权；切入任意启用 gateway 的供应商前先做 `.orig` 备份再移除冲突键。
fn strip_conflicting_agy_model_provider(home_dir: &Path, backup_dir: &Path) -> Result<(), String> {
    let agy_cli_settings = home_dir
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    if agy_cli_settings.is_file() {
        if let Ok(raw) = fs::read_to_string(&agy_cli_settings) {
            if let Ok(mut sdoc) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
            {
                if sdoc
                    .as_object()
                    .is_some_and(|m| m.contains_key("modelProvider"))
                {
                    backup_once(&agy_cli_settings, backup_dir, "agy-cli-settings.json")?;
                    if let Some(m) = sdoc.as_object_mut() {
                        m.remove("modelProvider");
                    }
                    if let Ok(sbytes) = serde_json::to_vec_pretty(&sdoc) {
                        atomic_write_bytes(&agy_cli_settings, &sbytes)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// 按 CC Switch 原生 `settings_config` 格式将指定供应商卡片精准落盘到对应 CLI 的 Live 配置文件。
fn apply_ccswitch_provider_settings_to_live(
    home_dir: &Path,
    cfg_dirs: &CcSwitchConfigDirs,
    backup_dir: &Path,
    id: ComponentId,
    settings_config: &str,
) -> Result<(), String> {
    let val: Value = serde_json::from_str(settings_config)
        .map_err(|e| format!("解析 CC Switch 供应商配置 JSON 失败: {e}"))?;
    match id {
        ComponentId::Codex => {
            let dir = &cfg_dirs.codex_dir;
            let raw = val.get("config").and_then(Value::as_str).unwrap_or_default();
            // 老卡若只提供独立 API Key，绑定在卡片自己的端点，避免替换或复用全局 OAuth。
            let config = codex::card_credentials(raw, val.get("auth"), dir)?;
            codex::write_card(dir, &config)?;
            if config.trim().is_empty() {
                let path = dir.join(CODEX_MODEL_CATALOG_FILE);
                if path.is_file() { let _ = fs::remove_file(path); }
            } else {
                reconcile_codex_catalog_invariant(dir, &config, val.get("modelCatalog"))?;
            }
            Ok(())
        }
        ComponentId::Claude => {
            let settings_path = cfg_dirs.claude_dir.join("settings.json");
            sanitize_claude_settings_local(&cfg_dirs.claude_dir, backup_dir)?;
            let mut live_doc = read_json_object(&settings_path)?;
            if let (Some(live_map), Some(card_map)) =
                (live_doc.as_object_mut(), val.as_object())
            {
                strip_legacy_claude_provider_keys(live_map);
                if let Some(env_map) = live_map.get_mut("env").and_then(Value::as_object_mut) {
                    env_map.retain(|k, _| !is_legacy_claude_provider_env_key(k));
                }
                for (k, v) in card_map {
                    if k == "env" {
                        if let Some(card_env) = v.as_object() {
                            let target_env = live_map
                                .entry("env")
                                .or_insert_with(|| json!({}))
                                .as_object_mut();
                            if let Some(env_obj) = target_env {
                                for (ek, ev) in card_env {
                                    env_obj.insert(ek.clone(), ev.clone());
                                }
                            }
                        }
                    } else {
                        live_map.insert(k.clone(), v.clone());
                    }
                }
            }
            let bytes = serde_json::to_vec_pretty(&live_doc)
                .map_err(|e| format!("序列化 Claude settings.json 失败: {e}"))?;
            atomic_write_bytes(&settings_path, &bytes)
        }
        ComponentId::Agy => {
            let agy_path = cfg_dirs.agy_config_dir.join("config.json");
            let mut live_doc = read_json_object(&agy_path)?;
            if let (Some(live_map), Some(card_map)) =
                (live_doc.as_object_mut(), val.as_object())
            {
                // 声明式所有权清场：无论目标卡片是否为官方 `{}` 空卡，合并前必先移除受管 `gateway` 键，
                // 防止残留的 Token Matrix gateway 路由把官方 Antigravity 切换反弹回 TM。
                live_map.remove("gateway");
                for (k, v) in card_map {
                    live_map.insert(k.clone(), v.clone());
                }
            }
            let bytes = serde_json::to_vec_pretty(&live_doc)
                .map_err(|e| format!("序列化 Antigravity config.json 失败: {e}"))?;
            atomic_write_bytes(&agy_path, &bytes)?;

            // 若目标卡片启用了网关（含 Token Matrix 或第三方自定义网关），同步剥离冲突的 modelProvider
            let card_enables_gateway = val.get("gateway").is_some_and(|gw| {
                gw.get("enabled").and_then(Value::as_bool) != Some(false)
                    && gw
                        .get("url")
                        .and_then(Value::as_str)
                        .is_some_and(|u| !u.trim().is_empty())
            });
            if card_enables_gateway {
                strip_conflicting_agy_model_provider(home_dir, backup_dir)?;
            }
            Ok(())
        }
        ComponentId::Grok => {
            let grok_path = cfg_dirs.grok_dir.join("config.toml");
            let existing_raw = fs::read_to_string(&grok_path).unwrap_or_default();
            let gw_lower = effective_gateway_root().to_ascii_lowercase();
            let stripped = strip_tm_grok_sections(&existing_raw, &gw_lower);
            let card_toml = val
                .get("config")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(target_toml) = card_toml {
                let merged = merge_grok_card_into_live(&stripped, target_toml)?;
                atomic_write_bytes(&grok_path, merged.as_bytes())?;
            } else if stripped.trim().is_empty() {
                if grok_path.is_file() {
                    let _ = fs::remove_file(&grok_path);
                }
            } else {
                atomic_write_bytes(&grok_path, stripped.as_bytes())?;
            }
            Ok(())
        }
        _ => Err("仅支持切换命令行工具的配置".into()),
    }
}

fn restore_tm_snapshot_for_cli(
    home_dir: &Path,
    cfg_dirs: &CcSwitchConfigDirs,
    backup_dir: &Path,
    id: ComponentId,
    gateway_v1: &str,
) -> Result<bool, String> {
    if let Some(entry) = Native::for_client(cfg_dirs, id) {
        if backup_dir.join(format!("{}.tm-dir", entry.label)).exists()
            && !entry.same_directory(backup_dir)
        {
            return Err("配置目录已变更，请重新连接账号".into());
        }
    }
    if let Some(entry) = Native::candidate(home_dir, cfg_dirs, id, backup_dir) {
        if !entry.extra_settings_clear(home_dir, cfg_dirs) {
            return Err("检测到额外的供应商配置，请先核对当前账号".into());
        }
        return entry.restore_snapshot(backup_dir, gateway_v1);
    }
    match id {
        ComponentId::Codex => {
            let cfg_tm = backup_dir.join("codex-config.toml.tm");
            if !cfg_tm.is_file() {
                return Ok(false);
            }
            let raw_toml = fs::read_to_string(&cfg_tm)
                .map_err(|e| format!("读取缓存配置 {} 失败: {e}", cfg_tm.display()))?;
            let parsed = raw_toml.parse::<DocumentMut>().ok();
            let model = parsed
                .as_ref()
                .and_then(|d| d.get("model").and_then(|i| i.as_str()).map(str::to_owned))
                .unwrap_or_else(|| "gpt-5.2-codex".into());
            let review_model = parsed
                .as_ref()
                .and_then(|d| {
                    d.get("review_model")
                        .and_then(|i| i.as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| model.clone());
            let cached_key = parsed.as_ref()
                .and_then(codex::provider)
                .filter(|item| codex::points_to_gateway(item, gateway_v1))
                .and_then(|item| item.get("experimental_bearer_token"))
                .and_then(Item::as_str)
                .map(str::to_owned);
            let Some(api_key) = cached_key.filter(|k| !k.trim().is_empty()) else {
                return Ok(false);
            };
            let preserved_remote_url = parsed.as_ref().and_then(|d| {
                if d.get("model_catalog_json").is_some() {
                    return None;
                }
                codex::provider(d)
                    .and_then(|p| p.get("model_catalog_url"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
            let sanitized_toml = build_codex_config_toml(
                &raw_toml,
                &api_key,
                &model,
                &review_model,
                gateway_v1,
                preserved_remote_url.as_deref(),
            )?;
            codex::write_card(&cfg_dirs.codex_dir, &sanitized_toml)?;

            let catalog_tm = backup_dir.join("codex-model-catalog.json.tm");
            let catalog_dst = cfg_dirs.codex_dir.join(CODEX_MODEL_CATALOG_FILE);
            if preserved_remote_url.is_none() && catalog_tm.is_file() {
                if let Ok(bytes) = fs::read(&catalog_tm) {
                    atomic_write_bytes(&catalog_dst, &bytes)?;
                }
            }
            reconcile_codex_catalog_invariant(&cfg_dirs.codex_dir, &sanitized_toml, None)?;
            Ok(true)
        }
        ComponentId::Claude => {
            let claude_tm = backup_dir.join("claude-settings.json.tm");
            if !claude_tm.is_file() {
                return Ok(false);
            }
            sanitize_claude_settings_local(&cfg_dirs.claude_dir, backup_dir)?;
            let bytes = fs::read(&claude_tm)
                .map_err(|e| format!("读取缓存配置 {} 失败: {e}", claude_tm.display()))?;
            atomic_write_bytes(&cfg_dirs.claude_dir.join("settings.json"), &bytes)?;
            Ok(true)
        }
        ComponentId::Agy => {
            let agy_tm = backup_dir.join("agy-config.json.tm");
            if !agy_tm.is_file() {
                return Ok(false);
            }
            let bytes = fs::read(&agy_tm)
                .map_err(|e| format!("读取缓存配置 {} 失败: {e}", agy_tm.display()))?;
            atomic_write_bytes(&cfg_dirs.agy_config_dir.join("config.json"), &bytes)?;
            let cli_tm = backup_dir.join("agy-cli-settings.json.tm");
            if cli_tm.is_file() {
                if let Ok(cli_bytes) = fs::read(&cli_tm) {
                    let cli_dst = home_dir
                        .join(".gemini")
                        .join("antigravity-cli")
                        .join("settings.json");
                    atomic_write_bytes(&cli_dst, &cli_bytes)?;
                }
            }
            Ok(true)
        }
        ComponentId::Grok => {
            let grok_tm = backup_dir.join("grok-config.toml.tm");
            if !grok_tm.is_file() {
                return Ok(false);
            }
            let bytes = fs::read(&grok_tm)
                .map_err(|e| format!("读取缓存配置 {} 失败: {e}", grok_tm.display()))?;
            atomic_write_bytes(&cfg_dirs.grok_dir.join("config.toml"), &bytes)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn set_single_ccswitch_settings_pointer(
    settings_path: &Path,
    backup_dir: &Path,
    field: &str,
    provider_id: &str,
) -> Result<(), String> {
    if settings_path.is_file() {
        backup_once(settings_path, backup_dir, "cc-switch-settings.json")?;
    }
    let mut doc = read_json_object(settings_path)?;
    if let Some(map) = doc.as_object_mut() {
        map.insert(field.into(), json!(provider_id));
    }
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 CC Switch settings.json 失败: {e}"))?;
    atomic_write_bytes(settings_path, &bytes)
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
        let bytes = fs::read(target).map_err(|_| "无法读取待备份的配置".to_owned())?;
        atomic_write_bytes(&dest, &bytes)?;
    }
    Ok(())
}

fn atomic_write_bytes(path: &Path, content: &[u8]) -> Result<(), String> {
    super::fs_ops::atomic_write_bytes(path, content, super::fs_ops::WriteOptions::secret_0600())
        .map_err(|e| format!("写入配置文件失败: {e}"))
}

const LEGACY_CLAUDE_TOP_LEVEL_KEYS: &[&str] = &[
    "apiKeyHelper",
    "apiBaseUrl",
    "apiKey",
    "primaryModel",
    "smallFastModel",
    "model",
    "fallbackModel",
    "modelOverrides",
    "modelPicker",
    "advisorModel",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
];

const LEGACY_CLAUDE_ENV_EXACT_KEYS: &[&str] = &[
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
    "CLOUD_ML_REGION",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// 判断 `env` 中的键是否属于遗留第三方供应商/鉴权/模型覆写键（对齐 CC Switch v4.0.51 `floor.rs`）。
/// 显式豁免用户/AI 自行追加的 `ANTHROPIC_CUSTOM_MODEL_OPTION*`，避免升级或重装时覆盖用户自定义模型选项。
pub fn is_legacy_claude_provider_env_key(key: &str) -> bool {
    if key.starts_with("ANTHROPIC_CUSTOM_MODEL_OPTION") {
        return false;
    }
    key.starts_with("ANTHROPIC_")
        || key.starts_with("AWS_")
        || key.starts_with("VERTEX_REGION_")
        || (key.starts_with("CLAUDE_CODE_SKIP_") && key.ends_with("_AUTH"))
        || LEGACY_CLAUDE_ENV_EXACT_KEYS.contains(&key)
}

fn strip_legacy_claude_provider_keys(root_map: &mut serde_json::Map<String, Value>) {
    for key in LEGACY_CLAUDE_TOP_LEVEL_KEYS {
        root_map.remove(*key);
    }
}

fn apply_claude_env_entries(
    map: &mut serde_json::Map<String, Value>,
    api_key: &str,
    tiers: &ClaudeTierModels,
    gateway_root: &str,
    discovery_enabled: bool,
) {
    // 彻底清理遗留供应商凭据、云厂商协议开关与旧模型覆写键，
    // 保留用户自定义 env（如 DISABLE_TELEMETRY / API_TIMEOUT_MS / ANTHROPIC_CUSTOM_MODEL_OPTION*）
    map.retain(|k, _| !is_legacy_claude_provider_env_key(k));

    map.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(api_key));
    map.insert("ANTHROPIC_BASE_URL".into(), json!(gateway_root));
    // 仅在网关入口探活确认已切流至官网精简 Claude 目录后开启原生网关模型发现，
    // 避免服务端未切流前将主站数十个历史 Claude 模型倒灌进用户 Orca 下拉列表。
    if discovery_enabled {
        map.insert(
            "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY".into(),
            json!("1"),
        );
    }
    // 绝不写入 ANTHROPIC_MODEL 或已废弃的 ANTHROPIC_SMALL_FAST_MODEL，
    // 避免锁死 Claude Code `/model` 并在 CC Switch 中引发单模型全档回填。
    if let Some(opus) = tiers.opus.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_OPUS_MODEL".into(), json!(opus));
        if let Some(name) = tiers.opus_name.as_deref().filter(|s| !s.trim().is_empty()) {
            map.insert("ANTHROPIC_DEFAULT_OPUS_MODEL_NAME".into(), json!(name));
        }
    }
    if let Some(sonnet) = tiers.sonnet.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_SONNET_MODEL".into(), json!(sonnet));
        if let Some(name) = tiers.sonnet_name.as_deref().filter(|s| !s.trim().is_empty()) {
            map.insert("ANTHROPIC_DEFAULT_SONNET_MODEL_NAME".into(), json!(name));
        }
    }
    if let Some(haiku) = tiers.haiku.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL".into(), json!(haiku));
        if let Some(name) = tiers.haiku_name.as_deref().filter(|s| !s.trim().is_empty()) {
            map.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME".into(), json!(name));
        }
    }
    if let Some(fable) = tiers.fable.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_FABLE_MODEL".into(), json!(fable));
        if let Some(name) = tiers.fable_name.as_deref().filter(|s| !s.trim().is_empty()) {
            map.insert("ANTHROPIC_DEFAULT_FABLE_MODEL_NAME".into(), json!(name));
        }
    }
}

/// 安装或迁移时预热 `{claude_dir}/cache/gateway-models.json`，严格匹配 Claude Code 原生 Zod Schema：
/// - `models[].id` 必须含 `claude` 或 `anthropic`（不区分大小写）；
/// - `display_name` 仅在非空时输出（绝不写 `null`，否则 Claude Code `safeParse` 会整包丢弃）。
/// 联网后 Claude Code 会自动通过 `GET {ANTHROPIC_BASE_URL}/v1/models?limit=1000` 刷新并覆盖该缓存。
fn write_claude_gateway_models_cache(
    claude_dir: &Path,
    gateway_root: &str,
    catalog: &[ClaudeCatalogItem],
) -> Result<(), String> {
    let models: Vec<Value> = catalog
        .iter()
        .filter_map(|item| {
            let id = item.id.trim();
            if id.is_empty() {
                return None;
            }
            let lower = id.to_ascii_lowercase();
            if !lower.contains("claude") && !lower.contains("anthropic") {
                return None;
            }
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), json!(id));
            if let Some(name) = item
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("display_name".into(), json!(name));
            }
            if let Some(desc) = item
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("description".into(), json!(desc));
            }
            Some(Value::Object(obj))
        })
        .collect();
    if models.is_empty() {
        return Ok(());
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let payload = json!({
        "baseUrl": gateway_root,
        "fetchedAt": now_ms,
        "models": models,
    });
    let cache_path = claude_dir.join("cache").join("gateway-models.json");
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("序列化 Claude 网关模型缓存失败: {e}"))?;
    atomic_write_bytes(&cache_path, &bytes)
}

/// 清理 `~/.claude/settings.local.json` 中会覆盖 `settings.json` 的冲突供应商/模型键：
/// Claude Code 加载顺序中 `settings.local.json` 优先级高于 `settings.json`，若其中残留旧中转
/// `ANTHROPIC_BASE_URL` / `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_MODEL` 或顶层 `model` / `apiKeyHelper`，
/// 会直接绕过 Token Matrix 配置导致「装完探针通过但实际仍走老额度/老模型」。
/// 仅剥离冲突供应商键，完整保留用户的 `permissions`、`hooks`、`ANTHROPIC_CUSTOM_MODEL_OPTION*` 等个人配置，修改前先做 `.orig` 备份。
fn sanitize_claude_settings_local(claude_dir: &Path, backup_dir: &Path) -> Result<(), String> {
    let local_path = claude_dir.join("settings.local.json");
    if !local_path.is_file() {
        return Ok(());
    }
    let raw = match fs::read_to_string(&local_path) {
        Ok(s) => s,
        Err(_) => return Ok(()),
    };
    let Ok(mut doc) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return Ok(());
    };
    let Some(root) = doc.as_object_mut() else {
        return Ok(());
    };
    let has_top_conflict = LEGACY_CLAUDE_TOP_LEVEL_KEYS
        .iter()
        .any(|k| root.contains_key(*k));
    let has_env_conflict = root
        .get("env")
        .and_then(Value::as_object)
        .is_some_and(|m| m.keys().any(|k| is_legacy_claude_provider_env_key(k)));
    if !has_top_conflict && !has_env_conflict {
        return Ok(());
    }
    backup_once(&local_path, backup_dir, "claude-settings.local.json")?;
    strip_legacy_claude_provider_keys(root);
    if let Some(env_map) = root.get_mut("env").and_then(Value::as_object_mut) {
        env_map.retain(|k, _| !is_legacy_claude_provider_env_key(k));
        if env_map.is_empty() {
            root.remove("env");
        }
    }
    let serialized = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 Claude settings.local.json 失败: {e}"))?;
    atomic_write_bytes(&local_path, &serialized)
}

fn write_claude_live(
    claude_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    tiers: &ClaudeTierModels,
    claude_catalog: &[ClaudeCatalogItem],
    discovery_enabled: bool,
    gateway_root: &str,
) -> Result<(), String> {
    let settings_path = claude_dir.join("settings.json");
    let existing_raw = read_optional_config(&settings_path)?;
    let gw_lower = gateway_root.to_ascii_lowercase();
    if !existing_raw.is_empty() && !is_claude_json_token_matrix(&existing_raw, &gw_lower) {
        backup_once(&settings_path, backup_dir, "claude-settings.json")?;
    }

    let mut doc = read_json_object(&settings_path)?;
    if doc.get("env").is_some_and(|env| !env.is_object()) {
        return Err("Claude env 配置格式有误，未覆盖原文件".into());
    }
    let root_map = doc.as_object_mut().unwrap();
    // 移除所有可能覆盖 Token Matrix 凭据/模型选择器的遗留顶层供应商键，完整保留 permissions/hooks/theme 等用户配置
    strip_legacy_claude_provider_keys(root_map);
    let env_obj = root_map.entry("env").or_insert_with(|| json!({}));
    let map = env_obj.as_object_mut().unwrap();
    apply_claude_env_entries(map, api_key, tiers, gateway_root, discovery_enabled);

    let serialized = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?;
    atomic_write_bytes(&settings_path, &serialized)?;
    // 同步清理优先级更高的 ~/.claude/settings.local.json 中的冲突供应商/模型键（先备份，保留用户 permissions/hooks）
    sanitize_claude_settings_local(claude_dir, backup_dir)?;
    // 仅在网关发现已启用时预热初始缓存，消除弱网冷启动窗口期
    if discovery_enabled {
        let _ = write_claude_gateway_models_cache(claude_dir, gateway_root, claude_catalog);
    }
    Ok(())
}

fn humanize_codex_slug(slug: &str) -> String {
    let trimmed = slug.trim();
    if let Some(rest) = trimmed.strip_prefix("gpt-").or_else(|| trimmed.strip_prefix("GPT-")) {
        let parts: Vec<&str> = rest.split('-').collect();
        if let Some((first, tail)) = parts.split_first() {
            let mut out = format!("GPT-{first}");
            for part in tail {
                if part.is_empty() {
                    continue;
                }
                let mut chars = part.chars();
                if let Some(c) = chars.next() {
                    out.push(' ');
                    out.extend(c.to_uppercase());
                    out.push_str(chars.as_str());
                }
            }
            return out;
        }
    }
    trimmed.to_owned()
}

/// 生成 Codex CLI `model_catalog_json` 文件内容，使固定稳定版 Codex CLI 与 Orca
/// 能立即在模型选择器中展示并调用网关最新上线的全部模型（如 `gpt-6.3-astra`）。
pub fn build_codex_model_catalog_json(primary_model: &str, candidate_models: &[String]) -> Value {
    let mut ordered: Vec<String> = Vec::new();
    let mut push_unique = |slug: &str| {
        let trimmed = slug.trim();
        if trimmed.is_empty() {
            return;
        }
        if !ordered
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            ordered.push(trimmed.to_owned());
        }
    };

    push_unique(primary_model);
    for candidate in candidate_models {
        push_unique(candidate);
    }

    let models: Vec<Value> = ordered
        .into_iter()
        .enumerate()
        .map(|(idx, slug)| {
            let display_name = humanize_codex_slug(&slug);
            json!({
                "additional_speed_tiers": [],
                "availability_nux": null,
                "base_instructions": "You are Codex, a coding agent. You and the user share the same workspace and collaborate to achieve the user's goals.",
                "context_window": DEFAULT_CODEX_CONTEXT_WINDOW,
                "default_reasoning_level": "high",
                "default_reasoning_summary": "none",
                "description": display_name,
                "display_name": display_name,
                "effective_context_window_percent": 95,
                "experimental_supported_tools": [],
                "input_modalities": ["text", "image"],
                "max_context_window": DEFAULT_CODEX_CONTEXT_WINDOW,
                "priority": 1000 + idx,
                "service_tiers": [],
                "shell_type": "shell_command",
                "slug": slug,
                "support_verbosity": false,
                "supported_in_api": true,
                "supported_reasoning_levels": [
                    {
                        "description": "Fast responses with lighter reasoning",
                        "effort": "low"
                    },
                    {
                        "description": "Balances speed and reasoning depth for everyday tasks",
                        "effort": "medium"
                    },
                    {
                        "description": "Greater reasoning depth for complex problems",
                        "effort": "high"
                    },
                    {
                        "description": "Extra high reasoning depth for complex problems",
                        "effort": "xhigh"
                    }
                ],
                "supports_image_detail_original": false,
                "supports_parallel_tool_calls": true,
                "supports_reasoning_summaries": true,
                "supports_search_tool": false,
                "truncation_policy": {
                    "limit": 10000,
                    "mode": "bytes"
                },
                "upgrade": null,
                "visibility": "list"
            })
        })
        .collect();

    json!({ "models": models })
}

/// 检查 Codex `config.toml` 中是否残留了 Codex Desktop 专属、但被 `codex-cli 0.177+` 严格 Schema
/// 标记为未识别忽略的 `[computer_use]` 子字段（如 Windows 下的 `computer_use.windows.always_allowed_app_ids`）。
pub fn has_unrecognized_codex_computer_use_keys(doc: &DocumentMut) -> bool {
    let Some(cu_item) = doc.get("computer_use") else {
        return false;
    };
    let check_subkeys = |keys: Vec<&str>, allowed: &[&str]| -> bool {
        keys.into_iter().any(|k| !allowed.contains(&k))
    };
    let Some(cu_tbl) = cu_item.as_table_like() else {
        return false;
    };
    if check_subkeys(
        cu_tbl.iter().map(|(k, _)| k).collect(),
        &["default_app_access", "macos", "windows"],
    ) {
        return true;
    }
    if let Some(win_tbl) = cu_tbl.get("windows").and_then(|i| i.as_table_like()) {
        if check_subkeys(
            win_tbl.iter().map(|(k, _)| k).collect(),
            &["aumids", "exes"],
        ) {
            return true;
        }
    }
    if let Some(mac_tbl) = cu_tbl.get("macos").and_then(|i| i.as_table_like()) {
        if check_subkeys(
            mac_tbl.iter().map(|(k, _)| k).collect(),
            &["bundle_ids"],
        ) {
            return true;
        }
    }
    false
}

/// 清理 Codex Desktop 客户端写入但 `codex-cli 0.177+` 未识别的 `[computer_use]` 字段
/// （典型如 `computer_use.windows.always_allowed_app_ids`），同时保留合法的 `default_app_access`、`aumids`、`exes`、`bundle_ids`，
/// 并在子表清空后移除空表头，消除 Orca / Codex CLI 启动时的 `unrecognized configuration setting` 告警。
fn sanitize_codex_computer_use_table(doc: &mut DocumentMut) {
    let mut remove_cu = false;
    if let Some(cu_item) = doc.get_mut("computer_use") {
        if let Some(cu_tbl) = cu_item.as_table_like_mut() {
            let unknown_cu: Vec<String> = cu_tbl
                .iter()
                .map(|(k, _)| k.to_owned())
                .filter(|k| !matches!(k.as_str(), "default_app_access" | "macos" | "windows"))
                .collect();
            for k in unknown_cu {
                cu_tbl.remove(&k);
            }

            let mut remove_win = false;
            if let Some(win_item) = cu_tbl.get_mut("windows") {
                if let Some(win_tbl) = win_item.as_table_like_mut() {
                    let unknown_win: Vec<String> = win_tbl
                        .iter()
                        .map(|(k, _)| k.to_owned())
                        .filter(|k| !matches!(k.as_str(), "aumids" | "exes"))
                        .collect();
                    for k in unknown_win {
                        win_tbl.remove(&k);
                    }
                    remove_win = win_tbl.is_empty();
                }
            }
            if remove_win {
                cu_tbl.remove("windows");
            }

            let mut remove_mac = false;
            if let Some(mac_item) = cu_tbl.get_mut("macos") {
                if let Some(mac_tbl) = mac_item.as_table_like_mut() {
                    let unknown_mac: Vec<String> = mac_tbl
                        .iter()
                        .map(|(k, _)| k.to_owned())
                        .filter(|k| k.as_str() != "bundle_ids")
                        .collect();
                    for k in unknown_mac {
                        mac_tbl.remove(&k);
                    }
                    remove_mac = mac_tbl.is_empty();
                }
            }
            if remove_mac {
                cu_tbl.remove("macos");
            }

            remove_cu = cu_tbl.is_empty();
        }
    }
    if remove_cu {
        doc.remove("computer_use");
    }
}

/// 兼容修复 Codex Windows 桌面端同步 Bug（openai/codex#60131）：
/// 当文件内同时存在 `always_allowed_app_ids = [...]` 与 `[computer_use.windows.always_allowed_app_ids]` 导致重复键语法错误时，
/// 仅剥离冲突的 `always_allowed_app_ids` 段落以挽救用户其余合法 TOML 配置。
fn strip_malformed_codex_computer_use_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut skipping_section = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let header = trimmed
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim();
            skipping_section = header == "computer_use.windows.always_allowed_app_ids"
                || header.starts_with("computer_use.windows.always_allowed_app_ids.");
            if skipping_section {
                continue;
            }
        } else if skipping_section {
            continue;
        }
        let key_candidate = trimmed.split('=').next().unwrap_or("").trim();
        if key_candidate == "always_allowed_app_ids"
            || key_candidate == "computer_use.windows.always_allowed_app_ids"
        {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// 从候选模型中挑选适合 `review_model` 的轻量/次选模型；若无独立候选则回退为主模型。
pub fn pick_codex_review_model(primary_model: &str, candidate_models: &[String]) -> String {
    let primary_trimmed = primary_model.trim();
    if let Some(sol) = candidate_models.iter().find(|m| {
        let s = m.trim();
        !s.is_empty()
            && !s.eq_ignore_ascii_case(primary_trimmed)
            && (s.to_ascii_lowercase().contains("sol") || s.to_ascii_lowercase().contains("mini"))
    }) {
        return sol.trim().to_owned();
    }
    if let Some(second) = candidate_models.iter().find(|m| {
        let s = m.trim();
        !s.is_empty() && !s.eq_ignore_ascii_case(primary_trimmed)
    }) {
        return second.trim().to_owned();
    }
    primary_trimmed.to_owned()
}

/// 供无头 Codex 自愈沙箱复用：生成与生产环境完全一致的 Codex `config.toml`（不依赖 `auth.json`）。
/// 传入 `probe_nonce` 时自动写入 `X-TM-Install-Probe` 请求头，确保走网关免扫 body 快速免扣通道。
pub fn build_codex_config_toml_for_sandbox(
    api_key: &str,
    model: &str,
    candidate_models: &[String],
    gateway_v1: &str,
    probe_nonce: Option<&str>,
) -> Result<String, String> {
    let review_model = pick_codex_review_model(model, candidate_models);
    // 自愈沙箱保持自包含离线静态目录（不依赖外部在线目录接口可用性），
    // 并显式使用 medium 推理档位、关闭实时联网搜索与生图工具，避免排障沙箱在单步思考上空耗 300s 预算。
    let raw = build_codex_config_toml("", api_key, model, &review_model, gateway_v1, None)?;
    let mut doc: DocumentMut = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("解析自愈沙箱 Codex config.toml 失败: {e}"))?;
    doc["model_reasoning_effort"] = value("medium");
    doc["web_search"] = value("disabled");
    if let Some(features_tbl) = doc
        .get_mut("features")
        .and_then(|f| f.as_table_like_mut())
    {
        features_tbl.insert("image_generation", value(false));
    }
    let tuned = doc.to_string();
    match probe_nonce.map(str::trim).filter(|s| !s.is_empty()) {
        Some(nonce) => inject_codex_probe_header_toml(&tuned, nonce),
        None => Ok(tuned),
    }
}

/// 向隔离探针/自愈沙箱的 Codex `config.toml` 注入安装探针标识头（绝不改动用户真实 Live 配置）：
/// 1. 清理 `http_headers` / `env_http_headers` 中大小写冲突的 `x-tm-install-probe`，写入唯一权威 `X-TM-Install-Probe`
///    （HTTP 与 WebSocket 握手均会携带）；
/// 2. 仅在探针会话期间于隔离配置内设置 `supports_websockets = false` 作为纵深兜底，确保即便对端网关尚未开启 WS 探针豁免
///    或处于 HTTP 本地 Mock 网关下，探针与自愈流量也能稳定走 HTTP `POST /v1/responses` 免扣通道。
pub fn inject_codex_probe_header_toml(raw_toml: &str, nonce: &str) -> Result<String, String> {
    let clean = nonce.trim();
    if clean.is_empty() {
        return Ok(raw_toml.to_owned());
    }
    let mut doc: DocumentMut = raw_toml
        .parse::<DocumentMut>()
        .map_err(|e| format!("解析 Codex config.toml 失败: {e}"))?;
    let provider_key = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CODEX_PROVIDER_ID)
        .to_owned();

    if let Some(provider_tbl) = doc
        .get_mut("model_providers")
        .and_then(|v| v.as_table_like_mut())
        .and_then(|m| m.get_mut(&provider_key))
        .and_then(|v| v.as_table_like_mut())
    {
        // 移除可能覆写或重复发送 X-TM-Install-Probe 的 env_http_headers 冲突项
        match provider_tbl.get_mut("env_http_headers") {
            Some(Item::Value(TomlValue::InlineTable(tbl))) => {
                let dup_keys: Vec<String> = tbl
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("x-tm-install-probe"))
                    .map(|(k, _)| k.to_owned())
                    .collect();
                for k in dup_keys {
                    tbl.remove(&k);
                }
            }
            Some(Item::Table(tbl)) => {
                let dup_keys: Vec<String> = tbl
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("x-tm-install-probe"))
                    .map(|(k, _)| k.to_owned())
                    .collect();
                for k in dup_keys {
                    tbl.remove(&k);
                }
            }
            _ => {}
        }

        match provider_tbl.get_mut("http_headers") {
            Some(Item::Value(TomlValue::InlineTable(tbl))) => {
                let dup_keys: Vec<String> = tbl
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("x-tm-install-probe"))
                    .map(|(k, _)| k.to_owned())
                    .collect();
                for k in dup_keys {
                    tbl.remove(&k);
                }
                tbl.insert("X-TM-Install-Probe", TomlValue::from(clean));
            }
            Some(Item::Table(tbl)) => {
                let dup_keys: Vec<String> = tbl
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("x-tm-install-probe"))
                    .map(|(k, _)| k.to_owned())
                    .collect();
                for k in dup_keys {
                    tbl.remove(&k);
                }
                tbl["X-TM-Install-Probe"] = value(clean);
            }
            _ => {
                let mut headers = InlineTable::new();
                headers.insert("X-TM-Install-Probe", TomlValue::from(clean));
                provider_tbl.insert("http_headers", value(headers));
            }
        }

        provider_tbl.insert("supports_websockets", value(false));
    }
    Ok(doc.to_string())
}

fn build_codex_config_toml(
    existing_raw: &str,
    api_key: &str,
    model: &str,
    review_model: &str,
    gateway_v1: &str,
    remote_catalog_url: Option<&str>,
) -> Result<String, String> {
    let raw = existing_raw.trim_start_matches('\u{feff}');
    let mut doc = raw.parse::<DocumentMut>()
        .or_else(|_| strip_malformed_codex_computer_use_blocks(raw).parse::<DocumentMut>())
        .map_err(|_| "Codex 配置格式有误，未覆盖原文件".to_owned())?;
    codex::project_legacy_profile(&mut doc)?;
    let provider_id = codex::install_id(&doc, gateway_v1)?;

    // 清理旧配置中的路由冲突项及 Codex 0.177+ 已废弃顶层键；
    // 注意：DocumentMut::remove 仅移除根表顶层键，不会改动 [sandbox_workspace_write].network_access 等合法子表配置。
    for conflict_key in [
        "profile",
        "base_url",
        "openai_base_url",
        "chatgpt_base_url",
        "disable_response_storage",
        "network_access",
        "windows_wsl_setup_acknowledged",
        "requires_openai_auth",
        "experimental_bearer_token",
        "wire_api",
        "model_catalog_url",
    ] {
        doc.remove(conflict_key);
    }
    sanitize_codex_computer_use_table(&mut doc);

    doc["model_provider"] = value(provider_id);
    doc["model"] = value(model);
    if !review_model.trim().is_empty() {
        doc["review_model"] = value(review_model.trim());
    }
    if !doc.contains_key("web_search") { doc["web_search"] = value("live"); }
    let clean_remote_catalog = remote_catalog_url
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if clean_remote_catalog.is_some() {
        // Codex 一旦存在 model_catalog_json 即切入 StaticModelsManager（0 次 HTTP 请求）；
        // 启用在线目录时必须显式移除 model_catalog_json 以解锁原生动态模型发现。
        doc.remove("model_catalog_json");
    } else {
        doc["model_catalog_json"] = value(CODEX_MODEL_CATALOG_FILE);
    }

    // 不改变用户的审批、网络和沙箱策略，也不自动授予联网权限。
    if !doc.contains_key("model_providers") {
        doc["model_providers"] = Item::Table(Table::new());
    }
    let inline_providers = doc["model_providers"].is_inline_table();
    if let Some(providers) = doc["model_providers"].as_table_like_mut() {
        // 清理旧版安装器遗留的 token_matrix 供应商表，以及指向失效 CC Switch 本地代理（127.0.0.1:15721）的孤儿表
        if providers.get("token_matrix").is_some_and(|entry| codex::points_to_gateway(entry, gateway_v1)) {
            providers.remove("token_matrix");
        }
        let orphan_proxy_keys: Vec<String> = providers
            .iter()
            .filter_map(|(k, v)| {
                let base_url = v
                    .as_table_like()
                    .and_then(|t| t.get("base_url"))
                    .and_then(|b| b.as_str())
                    .unwrap_or("");
                contains_ccswitch_local_proxy_url(base_url).then(|| k.to_owned())
            })
            .collect();
        for k in orphan_proxy_keys {
            providers.remove(&k);
        }
        let model_catalog_url = match clean_remote_catalog {
            Some(url) => url.to_owned(),
            None => format!("{}/models", gateway_v1.trim_end_matches('/')),
        };
        let mut headers = InlineTable::new();
        headers.insert(
            CODEX_ACTOR_AUTH_HEADER,
            TomlValue::from(CODEX_ACTOR_AUTH_VALUE),
        );

        let mut openai_tbl = Table::new();
        openai_tbl["name"] = value(CODEX_PROVIDER_ID);
        openai_tbl["base_url"] = value(gateway_v1);
        openai_tbl["model_catalog_url"] = value(model_catalog_url);
        openai_tbl["wire_api"] = value("responses");
        openai_tbl["requires_openai_auth"] = value(false);
        openai_tbl["experimental_bearer_token"] = value(api_key);
        openai_tbl["http_headers"] = value(headers);
        if inline_providers {
            providers.insert(provider_id, value(openai_tbl.into_inline_table()));
        } else {
            providers.insert(provider_id, Item::Table(openai_tbl));
        }
    }

    if !doc.contains_key("features") {
        doc["features"] = Item::Table(Table::new());
    }
    let features = doc["features"].as_table_like_mut()
        .ok_or_else(|| "Codex features 配置格式有误，未覆盖原文件".to_owned())?;
    features.insert("api_key_model_discovery", value(true));
    features.insert("image_generation", value(true));
    if !features.contains_key("goals") { features.insert("goals", value(true)); }

    Ok(doc.to_string())
}

fn write_codex_live(
    codex_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    candidate_models: &[String],
    gateway_v1: &str,
    remote_catalog_url: Option<&str>,
) -> Result<(), String> {
    let config_path = codex_dir.join("config.toml");
    let catalog_path = codex_dir.join(CODEX_MODEL_CATALOG_FILE);
    let existing_toml = read_optional_config(&config_path)?;
    let original_path = backup_dir.join("codex-config.toml.orig");
    let source = codex::respect_original_slot(&existing_toml, &original_path, gateway_v1)?;
    let gw_root_lower = gateway_v1
        .trim_end_matches("/v1")
        .to_ascii_lowercase();
    if !is_codex_toml_token_matrix(&existing_toml, &gw_root_lower) {
        backup_once(&config_path, backup_dir, "codex-config.toml")?;
        backup_once(&catalog_path, backup_dir, "codex-model-catalog.json")?;
    }

    let clean_remote = remote_catalog_url
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let review_model = pick_codex_review_model(model, candidate_models);
    let updated_toml = build_codex_config_toml(
        &source,
        api_key,
        model,
        &review_model,
        gateway_v1,
        clean_remote,
    )?;
    if clean_remote.is_some() {
        // 切换至在线动态发现时移除旧版遗留静态目录文件，保持目录整洁
        if catalog_path.is_file() {
            let _ = fs::remove_file(&catalog_path);
        }
    } else {
        let catalog_doc = build_codex_model_catalog_json(model, candidate_models);
        let catalog_bytes = serde_json::to_vec_pretty(&catalog_doc)
            .map_err(|e| format!("序列化 Codex 模型目录失败: {e}"))?;
        atomic_write_bytes(&catalog_path, &catalog_bytes)?;
    }

    // 采用 requires_openai_auth = false + experimental_bearer_token，全程不触碰、不清空用户原有 auth.json（保留 ChatGPT OAuth / 官方凭据）
    atomic_write_bytes(&config_path, updated_toml.as_bytes())
}

/// 同步更新 `~/.cc-switch/settings.json` 中的当前激活供应商指针（`currentProviderClaude` / `currentProviderCodex`）。
/// CC Switch 启动及切换面板时同时依赖 `providers.is_current` 与 `settings.json` 指针，缺失后者会导致新增卡片但未选中生效。
fn sync_ccswitch_settings_json(
    settings_path: &Path,
    backup_dir: &Path,
    selection: &AgentSelection,
) -> Result<(), String> {
    if settings_path.is_file() {
        backup_once(settings_path, backup_dir, "cc-switch-settings.json")?;
    }
    let mut doc = read_json_object(settings_path)?;
    let map = doc.as_object_mut().unwrap();
    if selection.claude_model.is_some() {
        map.insert("currentProviderClaude".into(), json!(PROVIDER_ID));
    }
    if selection.codex_model.is_some() {
        map.insert("currentProviderCodex".into(), json!(PROVIDER_ID));
    }
    if selection.agy_model.is_some() {
        map.insert("currentProviderAgy".into(), json!(PROVIDER_ID));
    }
    if selection.grok_model.is_some() {
        map.insert("currentProviderGrokbuild".into(), json!(PROVIDER_ID));
    }
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 CC Switch settings.json 失败: {e}"))?;
    atomic_write_bytes(settings_path, &bytes)
}

fn revert_single_ccswitch_settings_pointer(
    settings_path: &Path,
    field: &str,
    fallback: Option<&str>,
) -> Result<(), String> {
    let raw = fs::read_to_string(settings_path).unwrap_or_default();
    let Ok(mut doc) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    let Some(map) = doc.as_object_mut() else {
        return Ok(());
    };
    if map.get(field).and_then(Value::as_str) == Some(PROVIDER_ID) {
        match fallback {
            Some(prev) => {
                map.insert(field.into(), json!(prev));
            }
            None => {
                map.remove(field);
            }
        }
        let bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|e| format!("序列化 CC Switch settings.json 失败: {e}"))?;
        atomic_write_bytes(settings_path, &bytes)?;
    }
    Ok(())
}

fn revert_ccswitch_settings_pointers(
    settings_path: &Path,
    fallback_claude: Option<&str>,
    fallback_codex: Option<&str>,
    fallback_agy: Option<&str>,
    fallback_grok: Option<&str>,
) -> Result<(), String> {
    let raw = fs::read_to_string(settings_path).unwrap_or_default();
    let Ok(mut doc) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    let Some(map) = doc.as_object_mut() else {
        return Ok(());
    };
    let mut changed = false;
    for (field, fallback) in [
        ("currentProviderClaude", fallback_claude),
        ("currentProviderCodex", fallback_codex),
        ("currentProviderAgy", fallback_agy),
        ("currentProviderGrokbuild", fallback_grok),
    ] {
        if map.get(field).and_then(Value::as_str) == Some(PROVIDER_ID) {
            match fallback {
                Some(prev) => {
                    map.insert(field.into(), json!(prev));
                }
                None => {
                    map.remove(field);
                }
            }
            changed = true;
        }
    }
    if changed {
        let bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|e| format!("序列化 CC Switch settings.json 失败: {e}"))?;
        atomic_write_bytes(settings_path, &bytes)?;
    }
    Ok(())
}

fn write_agy_live(
    home_dir: &Path,
    agy_config_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    gateway_root: &str,
) -> Result<(), String> {
    let agy_path = agy_config_dir.join("config.json");
    let existing_raw = read_optional_config(&agy_path)?;
    let gw_lower = gateway_root.to_ascii_lowercase();
    if !existing_raw.is_empty() && !is_agy_json_token_matrix(&existing_raw, &gw_lower) {
        backup_once(&agy_path, backup_dir, "agy-config.json")?;
    }

    let mut doc = read_json_object(&agy_path)?;
    doc["gateway"] = json!({
        "enabled": true,
        "url": gateway_root,
        "apiKey": api_key,
        "model": model,
    });
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 Antigravity 配置失败: {e}"))?;
    atomic_write_bytes(&agy_path, &bytes)?;

    strip_conflicting_agy_model_provider(home_dir, backup_dir)?;
    Ok(())
}

/// 剥离 `~/.grok/config.toml` 中指向 Token Matrix 网关或失效本地代理 (`PROXY_MANAGED` / `127.0.0.1:15721`)
/// 的 `[model.*]` 表与指向它们的 `[models].default`，100% 保留用户其他 `[cli]` / `[ui]` / `[mcp_servers]` 与自定义模型表。
fn strip_tm_grok_sections(raw: &str, gw_lower: &str) -> String {
    strip_grok_sections(raw, gw_lower, true)
}

fn strip_grok_sections(raw: &str, gw_lower: &str, remove_proxy: bool) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let Ok(mut doc) = raw.parse::<DocumentMut>() else {
        return String::new();
    };
    let mut removed_names: Vec<String> = Vec::new();
    let mut remove_model_root = false;
    if let Some(model_tbl) = doc.get_mut("model").and_then(|m| m.as_table_like_mut()) {
        let to_remove: Vec<String> = model_tbl
            .iter()
            .filter_map(|(k, v)| {
                let tbl = v.as_table_like()?;
                let base_url = tbl.get("base_url").and_then(|b| b.as_str()).unwrap_or("");
                let api_key = tbl.get("api_key").and_then(|b| b.as_str()).unwrap_or("");
                let is_tm = matches_gateway(base_url, gw_lower);
                let is_proxy = contains_proxy_placeholder(base_url) || contains_proxy_placeholder(api_key);
                (is_tm || (remove_proxy && is_proxy)).then(|| k.to_owned())
            })
            .collect();
        for key in to_remove {
            model_tbl.remove(&key);
            removed_names.push(key);
        }
        remove_model_root = model_tbl.is_empty();
    }
    if remove_model_root {
        doc.remove("model");
    }

    let mut remove_models_root = false;
    if let Some(models_tbl) = doc.get_mut("models").and_then(|m| m.as_table_like_mut()) {
        for role_key in ["default", "session_summary", "web_search", "image_description"] {
            let role_removed = models_tbl
                .get(role_key)
                .and_then(|v| v.as_str())
                .is_some_and(|d| removed_names.iter().any(|r| r == d));
            if role_removed {
                models_tbl.remove(role_key);
            }
        }
        remove_models_root = models_tbl.is_empty();
    }
    if remove_models_root {
        doc.remove("models");
    }
    doc.to_string()
}

/// 将 CC Switch `grokbuild` 供应商卡片 TOML（`[models].default` + `[model."<name>"]`）无损合并进用户现有 Live `config.toml`，
/// 严格对齐 CC Switch v4.0.65 `live/project/grok.rs` 的单表投影语义，不破坏用户其余段落。
fn merge_grok_card_into_live(live_raw: &str, card_toml: &str) -> Result<String, String> {
    let card_doc: DocumentMut = card_toml
        .parse::<DocumentMut>()
        .map_err(|e| format!("解析 Grok Build 供应商 TOML 失败: {e}"))?;
    let mut live_doc: DocumentMut = if live_raw.trim().is_empty() {
        DocumentMut::new()
    } else {
        live_raw.trim_start_matches('\u{feff}').parse::<DocumentMut>().map_err(|_| "Grok 配置格式有误，未覆盖原文件".to_owned())?
    };

    if let Some(card_models_roles) = card_doc.get("models").and_then(|m| m.as_table_like()) {
        if !live_doc.contains_table("models") {
            live_doc["models"] = Item::Table(Table::new());
        }
        if let Some(models_tbl) = live_doc["models"].as_table_mut() {
            for role_key in ["default", "session_summary", "web_search", "image_description"] {
                if let Some(role_val) = card_models_roles
                    .get(role_key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    models_tbl[role_key] = value(role_val);
                }
            }
        }
    }

    if let Some(card_models) = card_doc.get("model").and_then(|m| m.as_table_like()) {
        if !live_doc.contains_table("model") {
            let mut m = Table::new();
            m.set_implicit(true);
            live_doc["model"] = Item::Table(m);
        }
        if let Some(live_models) = live_doc["model"].as_table_mut() {
            live_models.set_implicit(true);
            for (k, v) in card_models.iter() {
                live_models.insert(k, v.clone());
            }
        }
    }

    Ok(live_doc.to_string())
}

/// 将 Grok Build 模型 ID 格式化为与官方内置条目一致的可读模型显示名：
/// 如 `"grok-4.7"` -> `"Grok 4.7"`，`"grok-4.20-0309-reasoning"` -> `"Grok 4.20 0309 Reasoning"`，`"grok-5-fast"` -> `"Grok 5 Fast"`。
pub fn format_grok_model_display_name(model_id: &str) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return PROVIDER_NAME.to_owned();
    }
    let parts: Vec<String> = trimmed
        .split('-')
        .filter(|seg| !seg.is_empty())
        .map(|seg| {
            let mut chars = seg.chars();
            let Some(first) = chars.next() else {
                return String::new();
            };
            if first.is_ascii_alphabetic() {
                let mut out = String::with_capacity(seg.len());
                out.push(first.to_ascii_uppercase());
                for ch in chars {
                    out.push(ch.to_ascii_lowercase());
                }
                out
            } else {
                seg.to_owned()
            }
        })
        .collect();
    if parts.is_empty() {
        PROVIDER_NAME.to_owned()
    } else {
        parts.join(" ")
    }
}

/// 生成严格对齐 CC Switch v4.0.65 `grok_config::validate_config_toml` 契约的标准单表 Grok Build TOML：
/// `[models].default = "<model>"` + `[model."<model>"]`（含 `model` / `base_url` / `name` / `api_key` / `api_backend` / `context_window`）。
pub fn build_grok_provider_config_toml(
    api_key: &str,
    model: &str,
    gateway_v1: &str,
) -> String {
    let mut doc = DocumentMut::new();
    let mut models_tbl = Table::new();
    models_tbl["default"] = value(model);
    // Grok Build CLI 1.0.122 内置 session_summary/web_search/image_description 默认回落到 grok-4.6；
    // 统一绑定到当前已授权的主模型，避免后台标题生成与辅助调用静默越权请求未配置模型。
    models_tbl["session_summary"] = value(model);
    models_tbl["web_search"] = value(model);
    models_tbl["image_description"] = value(model);
    doc["models"] = Item::Table(models_tbl);

    let mut model_root = Table::new();
    model_root.set_implicit(true);
    let mut entry = Table::new();
    entry["model"] = value(model);
    entry["base_url"] = value(gateway_v1);
    entry["name"] = value(format_grok_model_display_name(model));
    entry["api_key"] = value(api_key);
    entry["api_backend"] = value("responses");
    entry["context_window"] = value(DEFAULT_GROK_CONTEXT_WINDOW);
    model_root.insert(model, Item::Table(entry));
    doc["model"] = Item::Table(model_root);
    doc.to_string()
}

/// 构建合并后的 Grok Build Live `~/.grok/config.toml`：
/// 保留用户既有的 `[cli]` / `[ui]` / `[mcp_servers]` 与非本站第三方 `[model.*]` 表，
/// 清理旧版 Token Matrix 模型表及失效本地代理占位表，再写入当前激活主模型表。
pub fn build_grok_config_toml(
    existing_raw: &str,
    api_key: &str,
    model: &str,
    gateway_v1: &str,
) -> Result<String, String> {
    let gw_root_lower = gateway_v1
        .trim_end_matches("/v1")
        .to_ascii_lowercase();
    let raw = existing_raw.trim_start_matches('\u{feff}');
    raw.parse::<DocumentMut>().map_err(|_| "Grok 配置格式有误，未覆盖原文件".to_owned())?;
    let cleaned = strip_tm_grok_sections(raw, &gw_root_lower);
    let card_toml = build_grok_provider_config_toml(api_key, model, gateway_v1);
    merge_grok_card_into_live(&cleaned, &card_toml)
}

/// 为隔离探针准备 `~/.grok/config.toml`：
/// 1. 清除与模型连通性无关的 `[mcp_servers]` / `[plugins]`；
/// 2. 确保目标探测模型 `target_model` 在 `[model."<target_model>"]` 中存在（若 Live 仅写了默认模型则自动继承其 `base_url` / `api_key`）；
/// 3. 在存在 `probe_nonce` 时写入 `[model."<target_model>".extra_headers]` `"X-TM-Install-Probe" = "<nonce>"`（经实测 Grok CLI 1.0.122 会随每次 `/v1/responses` 请求透传）。
pub fn inject_grok_probe_header_toml(
    raw_toml: &str,
    target_model: Option<&str>,
    probe_nonce: Option<&str>,
) -> Result<String, String> {
    let mut doc: DocumentMut = raw_toml
        .parse::<DocumentMut>()
        .map_err(|e| format!("解析 Grok Build config.toml 失败: {e}"))?;

    for noisy_key in ["mcp_servers", "plugins", "mcp"] {
        doc.remove(noisy_key);
    }

    let existing_default = doc
        .get("models")
        .and_then(|m| m.as_table_like())
        .and_then(|m| m.get("default"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let effective_model = target_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| existing_default.clone())
        .ok_or_else(|| "Grok Build config.toml 缺少默认模型配置".to_string())?;

    // 确保目标探测模型表存在：若探测次选模型且 Live 仅配置了默认模型，则复制默认表的网关与鉴权凭据
    let base_entry_clone: Option<Table> = doc
        .get("model")
        .and_then(|m| m.as_table_like())
        .and_then(|models| {
            models
                .get(&effective_model)
                .or_else(|| existing_default.as_deref().and_then(|d| models.get(d)))
                .or_else(|| models.iter().next().map(|(_, v)| v))
        })
        .and_then(|item| item.as_table().cloned());

    let mut target_entry = base_entry_clone
        .ok_or_else(|| "Grok Build config.toml 缺少有效的 [model.*] 配置表".to_string())?;
    target_entry["model"] = value(effective_model.as_str());

    if let Some(nonce) = probe_nonce.map(str::trim).filter(|s| !s.is_empty()) {
        if !target_entry.contains_table("extra_headers") {
            target_entry["extra_headers"] = Item::Table(Table::new());
        }
        if let Some(hdrs) = target_entry["extra_headers"].as_table_like_mut() {
            let dup_keys: Vec<String> = hdrs
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("x-tm-install-probe"))
                .map(|(k, _)| k.to_owned())
                .collect();
            for k in dup_keys {
                hdrs.remove(&k);
            }
            hdrs.insert("X-TM-Install-Probe", value(nonce));
        }
    }

    if !doc.contains_table("models") {
        doc["models"] = Item::Table(Table::new());
    }
    if let Some(models_tbl) = doc["models"].as_table_mut() {
        models_tbl["default"] = value(effective_model.as_str());
        models_tbl["session_summary"] = value(effective_model.as_str());
        models_tbl["web_search"] = value(effective_model.as_str());
        models_tbl["image_description"] = value(effective_model.as_str());
    }
    if !doc.contains_table("model") {
        let mut m = Table::new();
        m.set_implicit(true);
        doc["model"] = Item::Table(m);
    }
    if let Some(model_root) = doc["model"].as_table_mut() {
        model_root.set_implicit(true);
        model_root.insert(&effective_model, Item::Table(target_entry));
    }

    Ok(doc.to_string())
}

fn write_grok_live(
    grok_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    gateway_v1: &str,
) -> Result<(), String> {
    let config_path = grok_dir.join("config.toml");
    let existing_raw = read_optional_config(&config_path)?;
    let gw_root_lower = gateway_v1
        .trim_end_matches("/v1")
        .to_ascii_lowercase();
    if !existing_raw.trim().is_empty() && !is_grok_toml_token_matrix(&existing_raw, &gw_root_lower) {
        backup_once(&config_path, backup_dir, "grok-config.toml")?;
    }
    let updated = build_grok_config_toml(&existing_raw, api_key, model, gateway_v1)?;
    atomic_write_bytes(&config_path, updated.as_bytes())
}

#[derive(Default)]
struct PriorLiveConfigs {
    claude_settings_json: Option<String>,
    codex_settings_json: Option<String>,
    codex_alternate: bool,
    grok_settings_json: Option<String>,
}

/// 捕获安装前已存在的非 Token Matrix、非代理占位符的第三方 Live 配置，供写入 CC Switch DB 保留切回能力。
fn capture_prior_live_configs(cfg_dirs: &CcSwitchConfigDirs, gateway_root: &str) -> PriorLiveConfigs {
    let mut out = PriorLiveConfigs::default();
    let gw_lower = gateway_root.to_ascii_lowercase();

    let claude_path = cfg_dirs.claude_dir.join("settings.json");
    if let Ok(raw) = fs::read_to_string(&claude_path) {
        if !contains_proxy_placeholder(&raw) && !raw.to_ascii_lowercase().contains(&gw_lower) {
            if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
                let has_creds = doc.get("env").and_then(|e| {
                    e.get("ANTHROPIC_AUTH_TOKEN")
                        .or_else(|| e.get("ANTHROPIC_API_KEY"))
                        .or_else(|| e.get("ANTHROPIC_BASE_URL"))
                })
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
                if has_creds {
                    out.claude_settings_json = Some(doc.to_string());
                }
            }
        }
    }

    let codex_cfg_path = cfg_dirs.codex_dir.join("config.toml");
    let codex_auth_path = cfg_dirs.codex_dir.join("auth.json");
    let cfg_raw = fs::read_to_string(&codex_cfg_path).unwrap_or_default();
    let auth_raw = fs::read_to_string(&codex_auth_path).unwrap_or_default();
    if (!cfg_raw.trim().is_empty() || !auth_raw.trim().is_empty())
        && !contains_proxy_placeholder(&cfg_raw)
        && !contains_proxy_placeholder(&auth_raw)
        && !is_codex_toml_token_matrix(&cfg_raw, &gw_lower)
    {
        let cfg_obj = json!({
            "auth": {},
            "config": codex::with_local_settings(&cfg_raw, "").unwrap_or(cfg_raw),
        });
        out.codex_settings_json = Some(cfg_obj.to_string());
    }

    let grok_cfg_path = cfg_dirs.grok_dir.join("config.toml");
    if let Ok(raw) = fs::read_to_string(&grok_cfg_path) {
        if !raw.trim().is_empty()
            && !contains_proxy_placeholder(&raw)
            && !is_grok_toml_token_matrix(&raw, &gw_lower)
        {
            if let Ok(doc) = raw.parse::<DocumentMut>() {
                if doc.get("model").and_then(|m| m.as_table_like()).is_some_and(|t| !t.is_empty()) {
                    out.grok_settings_json = Some(json!({ "config": raw }).to_string());
                }
            }
        }
    }

    out
}

fn preserve_prior_provider_if_untracked(
    conn: &Connection,
    app_type: &str,
    settings_json: &str,
    now_ms: i64,
) {
    // Codex 的独立原配置可能对应另一批历史会话，不能因已有其他卡片而隐藏它。
    let existing_other: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM providers WHERE app_type = ?1 AND id != ?2",
            params![app_type, PROVIDER_ID],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if existing_other > 0 && app_type != "codex" {
        return;
    }
    let _ = conn.execute(
        "INSERT OR IGNORE INTO providers (id, app_type, name, settings_config, website_url, created_at, meta, is_current, in_failover_queue)
         VALUES (?1, ?2, ?3, ?4, '', ?5, '{}', 0, 0)",
        params![
            PRE_INSTALL_PROVIDER_ID,
            app_type,
            PRE_INSTALL_PROVIDER_NAME,
            settings_json,
            now_ms.saturating_sub(1000)
        ],
    );
}

struct CodexProviderSignals {
    active_base_url: Option<String>,
    uses_same_api_key: bool,
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// 严格按 URL Host 判断目标地址是否指向我站网关（生产 `token-matrix.com` / `*.token-matrix.com`，
/// 或当前 `gateway_v1` 同域；当 `gateway_v1` 为本机回环 Mock 时要求端口亦精确一致，绝不误伤 `127.0.0.1:15721` 本地代理或第三方域名）。
fn url_matches_our_gateway_host(raw_url: &str, gateway_v1: &str) -> bool {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    if host == "token-matrix.com" || host.ends_with(".token-matrix.com") {
        return true;
    }
    if let Ok(gw) = reqwest::Url::parse(gateway_v1.trim()) {
        if let Some(gw_host) = gw.host_str().map(|h| h.to_ascii_lowercase()) {
            if is_loopback_host(&gw_host) {
                return host == gw_host
                    && parsed.port_or_known_default() == gw.port_or_known_default();
            }
            return host == gw_host;
        }
    }
    false
}

fn extract_codex_provider_signals(
    settings_config: &str,
    current_api_key: &str,
) -> CodexProviderSignals {
    let mut signals = CodexProviderSignals {
        active_base_url: None,
        uses_same_api_key: false,
    };
    let clean_current_key = current_api_key.trim();
    let Ok(val) = serde_json::from_str::<Value>(settings_config.trim_start_matches('\u{feff}'))
    else {
        return signals;
    };

    if !clean_current_key.is_empty()
        && val
            .get("auth")
            .and_then(|a| a.get("OPENAI_API_KEY"))
            .and_then(Value::as_str)
            .is_some_and(|k| k.trim() == clean_current_key)
    {
        signals.uses_same_api_key = true;
    }

    let Some(toml_raw) = val.get("config").and_then(Value::as_str) else {
        return signals;
    };
    let Ok(doc) = toml_raw.parse::<DocumentMut>() else {
        return signals;
    };

    let top_base_url = doc
        .get("base_url")
        .or_else(|| doc.get("openai_base_url"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let active_provider_id = codex::active(&doc)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let providers_tbl = doc.get("model_providers").and_then(|v| v.as_table_like());

    let active_tbl = match (active_provider_id, providers_tbl) {
        (Some(pid), Some(mp)) => mp.get(pid).and_then(|v| v.as_table_like()),
        (None, Some(mp)) => {
            let mut candidate = None;
            for key in [CODEX_PROVIDER_ID, "token_matrix", "tokenmatrix"] {
                if let Some(tbl) = mp.get(key).and_then(|v| v.as_table_like()) {
                    candidate = Some(tbl);
                    break;
                }
            }
            if candidate.is_none() && mp.len() == 1 {
                candidate = mp.iter().next().and_then(|(_, v)| v.as_table_like());
            }
            candidate
        }
        _ => None,
    };

    if let Some(tbl) = active_tbl {
        if let Some(url) = tbl
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            signals.active_base_url = Some(url.to_owned());
        }
        if !clean_current_key.is_empty()
            && tbl
                .get("experimental_bearer_token")
                .and_then(|v| v.as_str())
                .is_some_and(|k| k.trim() == clean_current_key)
        {
            signals.uses_same_api_key = true;
        }
    }

    if signals.active_base_url.is_none() {
        signals.active_base_url = top_base_url;
    }

    signals
}

/// 保守精确判定 `providers` 表中 `app_type = 'codex'` 的某条记录是否为本站历史旧深链/旧版本残留重复卡：
/// - 绝不触碰唯一规范卡 `id = 'token-matrix'` 与安装前备份卡 `id = 'pre-install-backup'`；
/// - 若其生效 `base_url` 指向非本站域名，一律返回 `false`（100% 保护用户自有第三方中转供应商卡）；
/// - 仅当生效 `base_url` 明确指向本站网关域，且满足历史旧 ID（`tokenmatrix-*` 等）、同名 `Token Matrix`、
///   CC Switch 首次自动导入的 `default` 卡、或携带本次相同 API Key 时判定为重复旧卡；
/// - 无 `base_url` 时仅在同时满足历史 `tokenmatrix-*` ID、同名 `Token Matrix` 且 `website_url` 指向本站域名时清理（绝不误删 `openai-official` 空卡）。
fn is_legacy_token_matrix_codex_provider(
    id: &str,
    name: &str,
    settings_config: &str,
    website_url: Option<&str>,
    current_api_key: &str,
    gateway_v1: &str,
) -> bool {
    if id == PROVIDER_ID || id == PRE_INSTALL_PROVIDER_ID {
        return false;
    }

    let id_lower = id.trim().to_ascii_lowercase();
    let id_is_legacy_tm = id_lower == "tokenmatrix"
        || id_lower == "token_matrix"
        || id_lower.starts_with("tokenmatrix-")
        || id_lower.starts_with("token-matrix-")
        || id_lower.starts_with("token_matrix-");
    let norm_name: String = name
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect();
    let name_is_tm = norm_name == "tokenmatrix";
    let is_ccswitch_default_import =
        id_lower == "default" || id_lower.starts_with("default-");
    let website_is_our_host = website_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|u| url_matches_our_gateway_host(u, gateway_v1));

    let signals = extract_codex_provider_signals(settings_config, current_api_key);
    match signals.active_base_url.as_deref() {
        Some(base_url) => {
            if !url_matches_our_gateway_host(base_url, gateway_v1) {
                return false;
            }
            id_is_legacy_tm
                || name_is_tm
                || is_ccswitch_default_import
                || signals.uses_same_api_key
        }
        None => id_is_legacy_tm && name_is_tm && website_is_our_host,
    }
}

/// 清理 `cc-switch.db` 中残留的历史重复 Token Matrix Codex 旧卡及其关联 endpoints/health 记录，
/// 防止用户在 CC Switch 界面误点旧卡把 `config.toml` 生图请求头与 `/v1` 路由洗坏。
fn cleanup_legacy_token_matrix_codex_providers(
    conn: &Connection,
    current_api_key: &str,
    gateway_v1: &str,
) -> Result<usize, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT id, name, settings_config, website_url
         FROM providers
         WHERE app_type = 'codex' AND id != ?1",
    )?;
    let candidates: Vec<(String, String, String, Option<String>)> = stmt
        .query_map(params![PROVIDER_ID], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);

    let to_delete: Vec<String> = candidates
        .into_iter()
        .filter(|(id, name, cfg, website_url)| {
            is_legacy_token_matrix_codex_provider(
                id,
                name,
                cfg,
                website_url.as_deref(),
                current_api_key,
                gateway_v1,
            )
        })
        .map(|(id, _, _, _)| id)
        .collect();

    if to_delete.is_empty() {
        return Ok(0);
    }

    let has_endpoints: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_endpoints')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let has_health: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_health')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);

    let mut deleted = 0usize;
    for old_id in &to_delete {
        deleted += conn.execute(
            "DELETE FROM providers WHERE id = ?1 AND app_type = 'codex'",
            params![old_id],
        )?;
        if has_endpoints {
            let _ = conn.execute(
                "DELETE FROM provider_endpoints WHERE provider_id = ?1 AND app_type = 'codex'",
                params![old_id],
            );
        }
        if has_health {
            let _ = conn.execute(
                "DELETE FROM provider_health WHERE provider_id = ?1 AND app_type = 'codex'",
                params![old_id],
            );
        }
    }
    Ok(deleted)
}

/// 当 `~/.cc-switch/cc-switch.db` 已存在时，直接以 SQLite 事务同步供应商激活态。
fn sync_existing_ccswitch_db(
    db_path: &Path,
    api_key: &str,
    selection: &AgentSelection,
    gateway_root: &str,
    gateway_v1: &str,
    reset_orphan_proxy: bool,
    prior_live: &PriorLiveConfigs,
) -> Result<usize, String> {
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
        return Ok(0);
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    conn.execute_batch("SAVEPOINT matrix_setup_seed;")
        .map_err(|e| format!("开启 CC Switch 数据库写事务失败（请确认 CC Switch 未独占锁定数据库）: {e}"))?;

    let tx_res = (|| -> Result<usize, rusqlite::Error> {
        let mut cleaned_legacy_codex = 0usize;
        if reset_orphan_proxy {
            reset_db_proxy_flags(&conn);
        }

        if selection.claude_model.is_some() {
            if let Some(prior_claude) = &prior_live.claude_settings_json {
                preserve_prior_provider_if_untracked(&conn, "claude", prior_claude, now_ms);
            }
            let mut env_map = serde_json::Map::new();
            apply_claude_env_entries(
                &mut env_map,
                api_key,
                &selection.claude_tiers,
                gateway_root,
                selection.claude_gateway_discovery_enabled,
            );
            let cfg = json!({ "env": Value::Object(env_map) });
            upsert_provider_row(&conn, "claude", &cfg.to_string(), gateway_root, gateway_root, now_ms)?;
        }
        if let Some(model) = &selection.codex_model {
            cleaned_legacy_codex =
                cleanup_legacy_token_matrix_codex_providers(&conn, api_key, gateway_v1)?;
            if let Some(prior_codex) = &prior_live.codex_settings_json {
                preserve_prior_provider_if_untracked(&conn, "codex", prior_codex, now_ms);
            }
            let review_model = pick_codex_review_model(model, &selection.codex_models);
            let remote_url = selection
                .codex_remote_catalog_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let toml_str = build_codex_config_toml(
                "",
                api_key,
                model,
                &review_model,
                gateway_v1,
                remote_url,
            )
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
            // CC Switch 卡片也必须使用同一个受管 ID，不能把旧中转的 OpenAI 会话归给新网关。
            let toml_str = if prior_live.codex_alternate {
                codex::alternate_card(&toml_str)?
            } else {
                toml_str
            };
            // auth 保留空对象：切入 Token Matrix 时不破坏用户原有 ~/.codex/auth.json（含 ChatGPT OAuth）；
            // 在线目录模式下不写入 modelCatalog，确保在 CC Switch 切走再切回后仍走 model_catalog_url 在线发现。
            let cfg = if remote_url.is_some() {
                json!({
                    "auth": {},
                    "config": toml_str,
                })
            } else {
                let catalog_doc = build_codex_model_catalog_json(model, &selection.codex_models);
                json!({
                    "auth": {},
                    "config": toml_str,
                    "modelCatalog": catalog_doc,
                })
            };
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
        if let Some(model) = &selection.grok_model {
            if let Some(prior_grok) = &prior_live.grok_settings_json {
                preserve_prior_provider_if_untracked(&conn, "grokbuild", prior_grok, now_ms);
            }
            let toml_str = build_grok_provider_config_toml(api_key, model, gateway_v1);
            let cfg = json!({ "config": toml_str });
            upsert_provider_row(&conn, "grokbuild", &cfg.to_string(), gateway_v1, gateway_root, now_ms)?;
        }
        Ok(cleaned_legacy_codex)
    })();

    match tx_res {
        Ok(cleaned) => conn
            .execute_batch("RELEASE matrix_setup_seed;")
            .map(|()| cleaned)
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

    let has_health: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_health')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if has_health {
        let _ = conn.execute(
            "UPDATE provider_health SET is_healthy = 1, consecutive_failures = 0, last_error = NULL
             WHERE provider_id = ?1 AND app_type = ?2",
            params![PROVIDER_ID, app_type],
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn init_mock_ccswitch_db(db_path: &Path) {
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
        // 新版 Codex 配置采用 experimental_bearer_token，不强制创建或修改 auth.json
        assert!(!home.join(".codex/auth.json").exists());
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
                codex_models: Vec::new(),
                codex_remote_catalog_url: None,
                claude_model: Some("claude-sonnet-4-6".into()),
                claude_tiers: ClaudeTierModels::default(),
                claude_catalog: Vec::new(),
                claude_gateway_discovery_enabled: false,
                agy_model: None,
                grok_model: None,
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

    #[test]
    fn codex_live_scrubs_chatgpt_oauth_tokens_forces_file_store_and_activates_ccswitch_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // 模拟老用户：Codex 留有 ChatGPT OAuth token 与 keyring / profile，CC Switch settings.json 指向旧供应商
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/auth.json"),
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"eyJ-old-chatgpt-jwt","refresh_token":"rt-old"},"last_refresh":"2026-10-01T00:00:00Z","OPENAI_API_KEY":null}"#,
        )
        .unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "profile = \"work\"\ncli_auth_credentials_store = \"keyring\"\nmodel_provider = \"openai\"\n\n[features]\ncode_mode = true\n",
        )
        .unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);
        fs::write(
            home.join(".cc-switch/settings.json"),
            r#"{"language":"zh","currentProviderClaude":"legacy-provider","currentProviderCodex":"old-codex-id"}"#,
        )
        .unwrap();

        seed_silent_configuration(home, "sk-tm-fresh-key", &AgentSelection::default()).unwrap();

        // 1. 新版 Codex 配置采用 requires_openai_auth=false + experimental_bearer_token，原 ChatGPT OAuth auth.json 必须 100% 原样无损保留
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".codex/auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["auth_mode"], "chatgpt");
        assert_eq!(auth["tokens"]["access_token"], "eyJ-old-chatgpt-jwt");

        // 2. Codex config.toml 必须配置 model_provider = "OpenAI"、experimental_bearer_token、清理冲突 profile，同时保留用户已有 [features] 字段
        let cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(cfg.contains("model_provider = \"OpenAI\""));
        assert!(cfg.contains("requires_openai_auth = false"));
        assert!(cfg.contains("experimental_bearer_token = \"sk-tm-fresh-key\""));
        assert!(cfg.contains("x-openai-actor-authorization"));
        assert!(!cfg.contains("profile = \"work\""));
        assert!(cfg.contains("code_mode = true"));
        assert!(cfg.contains("api_key_model_discovery = true"));

        // 3. CC Switch settings.json 必须同步激活 token-matrix，并保留原有偏好字段
        let cc_settings: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".cc-switch/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cc_settings["language"], "zh");
        assert_eq!(cc_settings["currentProviderClaude"], "token-matrix");
        assert_eq!(cc_settings["currentProviderCodex"], "token-matrix");

        // 4. 原始备份完整保留，一键恢复后切回旧指针与旧 auth.json
        restore_original_configs_with_state(home, false).unwrap();
        let restored_cc: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".cc-switch/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(restored_cc["currentProviderClaude"], "legacy-provider");
        assert_eq!(restored_cc["currentProviderCodex"], "old-codex-id");
        let restored_auth: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".codex/auth.json")).unwrap())
                .unwrap();
        assert_eq!(restored_auth["auth_mode"], "chatgpt");
    }

    #[test]
    fn cleans_third_party_claude_agy_conflicts_and_preserves_untracked_prior_provider_in_ccswitch() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // 1. 已有第三方 Claude 中转配置（含 ANTHROPIC_API_KEY、apiKeyHelper 与专有默认模型）
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"theme":"dark","apiKeyHelper":"echo sk-old","env":{"ANTHROPIC_API_KEY":"sk-third-party","ANTHROPIC_BASE_URL":"https://other.relay","ANTHROPIC_DEFAULT_SONNET_MODEL":"other-sonnet"}}"#,
        )
        .unwrap();

        // 2. 已有第三方 Codex 配置（含顶层 openai_base_url）
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "openai_base_url = \"https://other.openai\"\nmodel_provider = \"other\"\n",
        )
        .unwrap();
        fs::write(
            home.join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":"sk-other-codex"}"#,
        )
        .unwrap();

        // 3. 已有第三方 Antigravity settings.json 含冲突 modelProvider
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/settings.json"),
            r#"{"theme":"light","modelProvider":"gemini-api-key"}"#,
        )
        .unwrap();

        // 4. CC Switch DB 已存在但尚无 codex 供应商记录
        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);

        seed_silent_configuration(home, "sk-tm-clean-key", &AgentSelection::default()).unwrap();

        let claude_live: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_live["theme"], "dark");
        assert!(claude_live.get("apiKeyHelper").is_none());
        assert!(claude_live["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(claude_live["env"].get("ANTHROPIC_DEFAULT_SONNET_MODEL").is_none());
        assert_eq!(claude_live["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-tm-clean-key");

        let codex_cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(!codex_cfg.contains("openai_base_url"));
        assert!(codex_cfg.contains("model_provider = \"OpenAI\""));
        assert!(codex_cfg.contains("experimental_bearer_token = \"sk-tm-clean-key\""));

        let agy_cli_settings: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/antigravity-cli/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(agy_cli_settings["theme"], "light");
        assert!(agy_cli_settings.get("modelProvider").is_none());

        // CC Switch DB 中 codex 既激活了 token-matrix，也自动保留了安装前原配置供随时切回
        let conn = Connection::open(&db_path).unwrap();
        let codex_tm_current: i32 = conn
            .query_row(
                "SELECT is_current FROM providers WHERE id = 'token-matrix' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let codex_backup_current: i32 = conn
            .query_row(
                "SELECT is_current FROM providers WHERE id = 'pre-install-backup' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(codex_tm_current, 1);
        assert_eq!(codex_backup_current, 0);

        // 一键还原后，Agy settings.json 里的原 modelProvider 也能恢复，且生成的 Codex catalog 文件被清理
        restore_original_configs_with_state(home, false).unwrap();
        let restored_agy_settings: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/antigravity-cli/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(restored_agy_settings["modelProvider"], "gemini-api-key");
        assert!(!home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).exists());
    }

    #[test]
    fn writes_codex_model_catalog_and_claude_tier_env_for_latest_models_in_orca_and_ccswitch() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);

        let selection = AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec![
                "gpt-6.3-astra".into(),
                "gpt-6.3-sol".into(),
                "gpt-6.2-astra".into(),
            ],
            codex_remote_catalog_url: None,
            claude_model: Some("claude-sonnet-5-5".into()),
            claude_tiers: ClaudeTierModels {
                opus: Some("claude-opus-5-5".into()),
                sonnet: Some("claude-sonnet-5-5".into()),
                haiku: Some("claude-haiku-5-5".into()),
                fable: Some("claude-fable-5-1".into()),
                ..Default::default()
            },
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: Some("gemini-4-carbon".into()),
            grok_model: None,
        };

        seed_silent_configuration(home, "sk-tm-latest-models", &selection).unwrap();

        // 1. Codex config.toml 指向生成的 token-matrix-model-catalog.json，且目录包含全部最新模型
        let codex_cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex_cfg.contains("model = \"gpt-6.3-astra\""));
        assert!(codex_cfg.contains("model_catalog_json = \"token-matrix-model-catalog.json\""));

        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".codex").join(CODEX_MODEL_CATALOG_FILE)).unwrap(),
        )
        .unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        assert_eq!(slugs, vec!["gpt-6.3-astra", "gpt-6.3-sol", "gpt-6.2-astra"]);

        // 2. Claude settings.json 与 CC Switch 卡片同步写入最新各档模型映射，且不写入锁死 /model 的 ANTHROPIC_MODEL / ANTHROPIC_SMALL_FAST_MODEL
        let claude_live: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert!(claude_live["env"].get("ANTHROPIC_MODEL").is_none());
        assert!(claude_live["env"].get("ANTHROPIC_SMALL_FAST_MODEL").is_none());
        assert_eq!(
            claude_live["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"],
            "claude-opus-5-5"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
            "claude-sonnet-5-5"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
            "claude-haiku-5-5"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL"],
            "claude-fable-5-1"
        );

        // 3. CC Switch DB 中 Codex Token Matrix 卡片同样自带 model_catalog_json，切换官方后再切回依然生效
        let conn = Connection::open(&db_path).unwrap();
        let codex_db_cfg: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = 'token-matrix' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let codex_db_val: Value = serde_json::from_str(&codex_db_cfg).unwrap();
        assert!(codex_db_val["config"]
            .as_str()
            .unwrap()
            .contains("model_catalog_json = \"token-matrix-model-catalog.json\""));

        let claude_db_cfg: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = 'token-matrix' AND app_type = 'claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let claude_db_val: Value = serde_json::from_str(&claude_db_cfg).unwrap();
        assert_eq!(
            claude_db_val["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"],
            "claude-opus-5-5"
        );
        assert!(claude_db_val["env"].get("ANTHROPIC_MODEL").is_none());
    }

    #[test]
    fn scrubs_all_legacy_claude_provider_keys_preserves_user_keys_and_honors_config_dir_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        let custom_claude_dir = home.join("custom-claude");
        fs::create_dir_all(&custom_claude_dir).unwrap();
        fs::write(
            custom_claude_dir.join("settings.json"),
            serde_json::to_string_pretty(&json!({
                "theme": "dark",
                "permissions": { "allow": ["Bash(ls:*)"] },
                "hooks": { "PreToolUse": [] },
                "enabledPlugins": { "foo": true },
                "statusLine": { "type": "command" },
                "apiKeyHelper": "echo bad",
                "apiBaseUrl": "https://old.example",
                "apiKey": "sk-old",
                "primaryModel": "old-primary",
                "smallFastModel": "old-fast",
                "model": "claude-3-5-sonnet",
                "fallbackModel": "claude-3-haiku",
                "modelOverrides": { "opus": "bad" },
                "modelPicker": { "default": "bad" },
                "advisorModel": "bad",
                "awsAuthRefresh": "aws sso login",
                "awsCredentialExport": "aws export",
                "gcpAuthRefresh": "gcloud auth",
                "env": {
                    "DISABLE_TELEMETRY": "1",
                    "API_TIMEOUT_MS": "300000",
                    "ANTHROPIC_API_KEY": "sk-legacy",
                    "ANTHROPIC_MODEL": "claude-sonnet-4-5",
                    "ANTHROPIC_SMALL_FAST_MODEL": "claude-haiku-4-5",
                    "ANTHROPIC_CUSTOM_HEADERS": "X-Old: 1",
                    "AWS_REGION": "us-east-1",
                    "VERTEX_REGION_CLAUDE_3_7_SONNET": "us-east5",
                    "CLAUDE_CODE_SKIP_BEDROCK_AUTH": "1",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "old-sub",
                    "CLOUD_ML_REGION": "global",
                    "GOOGLE_APPLICATION_CREDENTIALS": "/tmp/gcp.json",
                    "CLAUDE_CODE_OAUTH_TOKEN": "oauth-old",
                    "CLAUDE_CODE_USE_BEDROCK": "1",
                    "CLAUDE_CODE_USE_VERTEX": "1"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        fs::write(
            home.join(".cc-switch/settings.json"),
            r#"{"claudeConfigDir":"~/custom-claude"}"#,
        )
        .unwrap();

        let selection = AgentSelection {
            codex_model: None,
            codex_models: Vec::new(),
            codex_remote_catalog_url: None,
            claude_model: Some("claude-sonnet-5-5".into()),
            claude_tiers: ClaudeTierModels {
                opus: None,
                sonnet: Some("claude-sonnet-5-5".into()),
                haiku: None,
                fable: None,
                ..Default::default()
            },
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: Some("gemini-4-carbon".into()),
            grok_model: None,
        };

        seed_silent_configuration(home, "sk-tm-clean-v2", &selection).unwrap();

        let live: Value = serde_json::from_str(
            &fs::read_to_string(custom_claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        // 用户自有键全部保留
        assert_eq!(live["theme"], "dark");
        assert_eq!(live["permissions"]["allow"][0], "Bash(ls:*)");
        assert!(live.get("hooks").is_some());
        assert!(live.get("enabledPlugins").is_some());
        assert!(live.get("statusLine").is_some());
        assert_eq!(live["env"]["DISABLE_TELEMETRY"], "1");
        assert_eq!(live["env"]["API_TIMEOUT_MS"], "300000");

        // 遗留供应商键全部清除
        for top in LEGACY_CLAUDE_TOP_LEVEL_KEYS {
            assert!(live.get(*top).is_none(), "top key {top} should be removed");
        }
        let env_obj = live["env"].as_object().unwrap();
        for removed in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "AWS_REGION",
            "VERTEX_REGION_CLAUDE_3_7_SONNET",
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
            "CLAUDE_CODE_SUBAGENT_MODEL",
            "CLOUD_ML_REGION",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ] {
            assert!(!env_obj.contains_key(removed), "env key {removed} should be absent");
        }
        assert_eq!(env_obj["ANTHROPIC_AUTH_TOKEN"], "sk-tm-clean-v2");
        assert_eq!(env_obj["ANTHROPIC_BASE_URL"], GATEWAY_ROOT);
        assert_eq!(env_obj["ANTHROPIC_DEFAULT_SONNET_MODEL"], "claude-sonnet-5-5");

        // CC Switch settings.json 同步写入 currentProviderAgy
        let cc_settings: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".cc-switch/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cc_settings["currentProviderClaude"], "token-matrix");
        assert_eq!(cc_settings["currentProviderAgy"], "token-matrix");
    }

    #[test]
    fn codex_config_strips_deprecated_top_level_keys_without_touching_subtables() {
        let legacy = r#"
model_provider = "custom"
model = "gpt-5.2"
model_reasoning_effort = "high"
disable_response_storage = true
network_access = "enabled"
windows_wsl_setup_acknowledged = true

[sandbox_workspace_write]
network_access = true

[projects."C:\\work\\demo"]
trust_level = "trusted"
"#;
        let out = build_codex_config_toml(
            legacy,
            "sk-tm-unit",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            GATEWAY_OPENAI_V1,
            None,
        )
        .unwrap();
        let parsed: DocumentMut = out.parse().unwrap();

        assert!(parsed.get("disable_response_storage").is_none());
        assert!(parsed.get("network_access").is_none());
        assert!(parsed.get("windows_wsl_setup_acknowledged").is_none());
        assert_eq!(parsed["model_provider"].as_str(), Some("OpenAI"));
        assert_eq!(parsed["model"].as_str(), Some("gpt-6.3-astra"));
        assert_eq!(parsed["review_model"].as_str(), Some("gpt-6.2-sol"));
        assert_eq!(parsed["web_search"].as_str(), Some("live"));
        assert_eq!(
            parsed["model_providers"]["OpenAI"]["requires_openai_auth"].as_bool(),
            Some(false)
        );
        assert_eq!(
            parsed["model_providers"]["OpenAI"]["experimental_bearer_token"].as_str(),
            Some("sk-tm-unit")
        );
        assert_eq!(
            parsed["model_providers"]["OpenAI"]["model_catalog_url"].as_str(),
            Some("https://token-matrix.com/v1/models")
        );
        assert_eq!(
            parsed["features"]["api_key_model_discovery"].as_bool(),
            Some(true)
        );
        assert_eq!(parsed["features"]["image_generation"].as_bool(), Some(true));
        assert_eq!(parsed["features"]["goals"].as_bool(), Some(true));
        assert_eq!(parsed["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(
            parsed["sandbox_workspace_write"]["network_access"].as_bool(),
            Some(true)
        );
        assert_eq!(
            parsed["projects"]["C:\\work\\demo"]["trust_level"].as_str(),
            Some("trusted")
        );
    }

    #[test]
    fn cleanup_single_cli_restores_codex_backup_without_touching_claude_or_agy() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "model_provider = \"openai\"\nmodel = \"o3\"\n",
        )
        .unwrap();
        fs::write(
            home.join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":"sk-orig-codex"}"#,
        )
        .unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);

        seed_silent_configuration_with_state(
            home,
            "sk-tm-secret",
            &AgentSelection::default(),
            false,
        )
        .unwrap();

        // 仅卸载 Codex 配置
        let summary = cleanup_cli_config_with_state(home, ComponentId::Codex, false).unwrap();
        assert!(summary.restored_backup);
        assert!(summary.updated_db);

        // Codex 恢复为原配置，且 Token Matrix 模型目录已删除
        let codex_cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex_cfg.contains("model_provider = \"openai\""));
        assert!(!home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).exists());

        // Claude 与 Agy 仍保持 Token Matrix 配置不受影响
        let claude_cfg: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_cfg["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-tm-secret");
        let agy_cfg: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/config/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(agy_cfg["gateway"]["apiKey"], "sk-tm-secret");

        // CC Switch 数据库中仅移除了 codex 的 token-matrix，并切回 pre-install-backup；claude 仍激活 token-matrix
        let conn = Connection::open(&db_path).unwrap();
        let codex_tm: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM providers WHERE id = 'token-matrix' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let codex_prev_active: i32 = conn
            .query_row(
                "SELECT is_current FROM providers WHERE id = 'pre-install-backup' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let claude_tm_active: i32 = conn
            .query_row(
                "SELECT is_current FROM providers WHERE id = 'token-matrix' AND app_type = 'claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(codex_tm, 0);
        assert_eq!(codex_prev_active, 1);
        assert_eq!(claude_tm_active, 1);

        // ~/.cc-switch/settings.json 中仅回退 currentProviderCodex，currentProviderClaude 保持 token-matrix 不受影响
        let cc_settings: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".cc-switch/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cc_settings["currentProviderCodex"], "pre-install-backup");
        assert_eq!(cc_settings["currentProviderClaude"], "token-matrix");
    }


    #[test]
    fn cleanup_single_cli_without_orig_strips_only_token_matrix_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/settings.json"), r#"{"theme":"dark"}"#).unwrap();

        // 无 .orig 情况：删除刚才自动备份的 .orig 模拟无原始备份的纯新装场景
        seed_silent_configuration_with_state(
            home,
            "sk-tm-fresh",
            &AgentSelection::default(),
            false,
        )
        .unwrap();
        let _ = fs::remove_file(
            home.join(".cc-switch/matrix-setup-backups/claude-settings.json.orig"),
        );

        let claude_res = cleanup_cli_config_with_state(home, ComponentId::Claude, false).unwrap();
        assert!(!claude_res.restored_backup);
        assert!(claude_res.cleaned_live);
        let claude_after: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_after["theme"], "dark");
        assert!(claude_after.get("env").is_none());

        let codex_res = cleanup_cli_config_with_state(home, ComponentId::Codex, false).unwrap();
        assert!(codex_res.cleaned_live);
        assert!(!home.join(".codex/config.toml").exists());
        assert!(!home.join(".codex/auth.json").exists());
        assert!(!home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).exists());
    }

    #[test]
    fn codex_config_strips_windows_computer_use_always_allowed_app_ids_in_all_forms() {
        // 1. Boolean table form written by Codex Windows Desktop -> completely pruned without empty headers
        let table_form = r#"
approval_policy = "on-request"

[computer_use.windows.always_allowed_app_ids]
"msedge.exe" = true
"steam.exe" = true
"#;
        let out_table = build_codex_config_toml(
            table_form,
            "sk-tm-cu",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            GATEWAY_OPENAI_V1,
            None,
        )
        .unwrap();
        let parsed_table: DocumentMut = out_table.parse().unwrap();
        assert!(!has_unrecognized_codex_computer_use_keys(&parsed_table));
        assert!(parsed_table.get("computer_use").is_none());
        assert!(!out_table.contains("always_allowed_app_ids"));
        assert!(!out_table.contains("[computer_use"));
        assert_eq!(
            parsed_table.get("approval_policy").and_then(|v| v.as_str()),
            Some("on-request")
        );

        // 2. Array form + valid aumids/default_app_access -> strips always_allowed_app_ids, preserves valid keys
        let mixed_form = r#"
[computer_use]
default_app_access = "deny"

[computer_use.windows]
always_allowed_app_ids = ["msedge.exe"]

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "deny"
"#;
        let out_mixed = build_codex_config_toml(
            mixed_form,
            "sk-tm-cu",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            GATEWAY_OPENAI_V1,
            None,
        )
        .unwrap();
        let parsed_mixed: DocumentMut = out_mixed.parse().unwrap();
        assert!(!has_unrecognized_codex_computer_use_keys(&parsed_mixed));
        assert!(!out_mixed.contains("always_allowed_app_ids"));
        assert_eq!(
            parsed_mixed["computer_use"]["default_app_access"].as_str(),
            Some("deny")
        );
        assert_eq!(
            parsed_mixed["computer_use"]["windows"]["aumids"]["Microsoft.Paint_8wekyb3d8bbwe!App"]
                .as_str(),
            Some("deny")
        );

        // 3. Duplicate key malformed TOML (openai/codex#60131) -> salvages rest of config
        let malformed_dup = r#"
approval_policy = "never"

[computer_use.windows]
always_allowed_app_ids = ["qtcreator.exe"]

[mcp_servers.demo]
command = "npx"

[computer_use.windows.always_allowed_app_ids]
"msedge.exe" = true
"#;
        assert!(malformed_dup.parse::<DocumentMut>().is_err());
        let out_salvaged = build_codex_config_toml(
            malformed_dup,
            "sk-tm-cu",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            GATEWAY_OPENAI_V1,
            None,
        )
        .unwrap();
        let parsed_salvaged: DocumentMut = out_salvaged.parse().unwrap();
        assert!(!has_unrecognized_codex_computer_use_keys(&parsed_salvaged));
        assert!(!out_salvaged.contains("always_allowed_app_ids"));
        assert_eq!(
            parsed_salvaged
                .get("approval_policy")
                .and_then(|v| v.as_str()),
            Some("never")
        );
        assert_eq!(
            parsed_salvaged["mcp_servers"]["demo"]["command"].as_str(),
            Some("npx")
        );
    }

    #[test]
    fn repeated_seed_on_clean_machine_never_creates_fake_original_backup_and_preexisting_codex_toggles_bidirectionally() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // 仅 Codex 在安装前已有用户原配置（含 Windows Desktop 的 always_allowed_app_ids）；Claude 为全新安装
        fs::create_dir_all(home.join(".codex")).unwrap();
        let user_codex_toml = "model = \"gpt-5\"\n\n[computer_use.windows.always_allowed_app_ids]\n\"msedge.exe\" = true\n";
        let user_codex_auth = "{\"OPENAI_API_KEY\":\"sk-user-own-openai\"}\n";
        fs::write(home.join(".codex/config.toml"), user_codex_toml).unwrap();
        fs::write(home.join(".codex/auth.json"), user_codex_auth).unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);
        // 清掉 mock DB 预置的 claude legacy-provider，真实模拟 Claude 全新安装（无旧文件也无旧卡片）
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute("DELETE FROM providers WHERE app_type = 'claude'", [])
                .unwrap();
        }

        // 连续执行两次静默落盘：验证全新安装的 Claude 不会在第二次落盘时把 Token Matrix 自身配置误存为 .orig
        seed_silent_configuration_with_state(home, "sk-tm-first", &AgentSelection::default(), false)
            .unwrap();
        seed_silent_configuration_with_state(home, "sk-tm-second", &AgentSelection::default(), false)
            .unwrap();

        let claude_state = inspect_cli_config_state(home, ComponentId::Claude);
        assert!(!claude_state.has_original_config);
        assert_eq!(claude_state.mode, CliConfigMode::TokenMatrix);
        assert!(
            switch_cli_config_with_state(home, ComponentId::Claude, None, false).is_err(),
            "无安装前原配置的 CLI 不应允许切换原配置"
        );

        let codex_state = inspect_cli_config_state(home, ComponentId::Codex);
        assert!(codex_state.has_original_config);
        assert_eq!(codex_state.mode, CliConfigMode::TokenMatrix);
        let tm_toml = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(!tm_toml.contains("always_allowed_app_ids"));

        // 一键切换回用户原配置：原 config.toml（含 always_allowed_app_ids）与 auth.json 完整恢复，Claude 不受影响
        let mode_after_orig =
            switch_cli_config_with_state(home, ComponentId::Codex, None, false).unwrap();
        assert_eq!(mode_after_orig, CliConfigMode::Original);
        assert_eq!(
            inspect_cli_config_state(home, ComponentId::Codex).mode,
            CliConfigMode::Original
        );
        assert_eq!(
            fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
            user_codex_toml
        );
        assert_eq!(
            fs::read_to_string(home.join(".codex/auth.json")).unwrap(),
            user_codex_auth
        );
        assert!(!home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).exists());

        // 再次一键切回 Token Matrix（即使离线无 fallback_seed 也能从 .tm 快照无缝还原，且不含未识别配置告警）
        let mode_back_tm =
            switch_cli_config_with_state(home, ComponentId::Codex, None, false).unwrap();
        assert_eq!(mode_back_tm, CliConfigMode::TokenMatrix);
        assert_eq!(
            inspect_cli_config_state(home, ComponentId::Codex).mode,
            CliConfigMode::TokenMatrix
        );
        let restored_tm_toml = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(restored_tm_toml.contains("model_provider = \"OpenAI\""));
        assert!(restored_tm_toml.contains("experimental_bearer_token = \"sk-tm-second\""));
        assert!(!restored_tm_toml.contains("always_allowed_app_ids"));
        assert!(home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).is_file());
    }

    #[test]
    fn ccswitch_single_source_of_truth_tracks_external_provider_and_switches_by_id_without_touching_auth_json() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // 安装前已有用户自己的 Codex 配置和 ChatGPT OAuth auth.json
        fs::create_dir_all(home.join(".codex")).unwrap();
        let orig_toml = "model_provider = \"openai\"\nmodel = \"o3\"\n";
        let orig_oauth = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"eyJ-keep-me"}}"#;
        fs::write(home.join(".codex/config.toml"), orig_toml).unwrap();
        fs::write(home.join(".codex/auth.json"), orig_oauth).unwrap();

        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);

        seed_silent_configuration_with_state(home, "sk-tm-sot", &AgentSelection::default(), false)
            .unwrap();

        // 模拟用户在 CC Switch 中新增第三方供应商 B（relay-b）并切换过去
        let relay_b_toml = "model_provider = \"relay_b\"\nmodel = \"gpt-5.4\"\n\n[model_providers.relay_b]\nname = \"Relay B\"\nbase_url = \"https://relay-b.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"sk-relay-b\"\n";
        {
            let conn = Connection::open(&db_path).unwrap();
            let relay_b_cfg = json!({ "auth": {}, "config": relay_b_toml }).to_string();
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config, website_url, created_at, meta, is_current, in_failover_queue)
                 VALUES ('relay-b', 'codex', 'Relay B', ?1, 'https://relay-b.example', 9999999999999, '{}', 1, 0)",
                params![relay_b_cfg],
            )
            .unwrap();
            conn.execute(
                "UPDATE providers SET is_current = 0 WHERE app_type = 'codex' AND id != 'relay-b'",
                [],
            )
            .unwrap();
        }
        fs::write(home.join(".codex/config.toml"), relay_b_toml).unwrap();

        // 1. 安装助手必须准确识别为 External（而非误判为 Original 或 TokenMatrix），且列出全部 3 张卡片
        let state_ext = inspect_cli_config_state(home, ComponentId::Codex);
        assert_eq!(state_ext.mode, CliConfigMode::External);
        assert_eq!(state_ext.active_provider_id.as_deref(), Some("relay-b"));
        assert_eq!(state_ext.active_provider_name.as_deref(), Some("Relay B"));
        assert_eq!(state_ext.providers.len(), 3);

        // 2. 在安装助手显式点选「原配置」：精确回到安装前配置，同时 DB 指向 pre-install-backup（不删除 Relay B 卡片），并保护性备份 Relay B Live 到 .before-restore.bak
        let out_orig = switch_cli_provider_with_state(
            home,
            ComponentId::Codex,
            Some(PRE_INSTALL_PROVIDER_ID),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_orig.mode, CliConfigMode::Original);
        assert_eq!(out_orig.provider_id, PRE_INSTALL_PROVIDER_ID);
        assert_eq!(
            fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
            orig_toml
        );
        assert!(
            home.join(".cc-switch/matrix-setup-backups/codex-config.toml.before-restore.bak")
                .is_file()
        );
        let conn = Connection::open(&db_path).unwrap();
        let active_db_id: String = conn
            .query_row(
                "SELECT id FROM providers WHERE app_type = 'codex' AND is_current = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active_db_id, PRE_INSTALL_PROVIDER_ID);

        // 3. 在安装助手直接切回第三方 Relay B：Live 与 DB 同步切回 Relay B
        let out_b =
            switch_cli_provider_with_state(home, ComponentId::Codex, Some("relay-b"), None, false)
                .unwrap();
        assert_eq!(out_b.mode, CliConfigMode::External);
        assert_eq!(out_b.provider_id, "relay-b");
        assert_eq!(
            fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
            relay_b_toml
        );

        // 4. 再直接切回 Token Matrix（离线无需 fallback_seed，直接从 DB 卡片落盘）：
        let out_tm = switch_cli_provider_with_state(
            home,
            ComponentId::Codex,
            Some(PROVIDER_ID),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_tm.mode, CliConfigMode::TokenMatrix);
        let live_tm = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(live_tm.contains("model_provider = \"OpenAI\""));
        assert!(live_tm.contains("experimental_bearer_token = \"sk-tm-sot\""));

        // 全程用户的 ChatGPT OAuth auth.json 纹丝未动！
        assert_eq!(
            fs::read_to_string(home.join(".codex/auth.json")).unwrap(),
            orig_oauth
        );
    }

    #[test]
    fn enables_claude_gateway_discovery_preserves_custom_model_and_switches_codex_to_remote_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".cc-switch")).unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        let db_path = home.join(".cc-switch/cc-switch.db");
        init_mock_ccswitch_db(&db_path);

        // 模拟老用户（Rev 1）：已有旧静态 token-matrix-model-catalog.json，且 Claude 手动添加了自定义模型选项
        fs::write(
            home.join(".claude/settings.json"),
            serde_json::to_vec_pretty(&json!({
                "theme": "dark",
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "sk-tm-old",
                    "ANTHROPIC_BASE_URL": GATEWAY_ROOT,
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-opus-5-5",
                    "ANTHROPIC_CUSTOM_MODEL_OPTION": "claude-user-extra",
                    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME": "User Extra",
                    "ANTHROPIC_API_KEY": "sk-stale-third-party"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            format!(
                "model_provider = \"OpenAI\"\nmodel = \"gpt-6.2-sol\"\nmodel_catalog_json = \"{CODEX_MODEL_CATALOG_FILE}\"\n\n[model_providers.OpenAI]\nname = \"OpenAI\"\nbase_url = \"{GATEWAY_OPENAI_V1}\"\nmodel_catalog_url = \"{GATEWAY_OPENAI_V1}/models\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"sk-tm-old\"\n"
            ),
        )
        .unwrap();
        fs::write(
            home.join(".codex").join(CODEX_MODEL_CATALOG_FILE),
            r#"{"models":[{"slug":"gpt-6.2-sol"}]}"#,
        )
        .unwrap();

        let remote_url = "https://www.token-matrix.com/api/catalog/codex";
        let selection = AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec!["gpt-6.3-astra".into(), "gpt-6.2-sol".into()],
            codex_remote_catalog_url: Some(remote_url.into()),
            claude_model: Some("claude-sonnet-5-6".into()),
            claude_tiers: ClaudeTierModels {
                opus: Some("claude-opus-5-6".into()),
                sonnet: Some("claude-sonnet-5-6".into()),
                haiku: Some("claude-haiku-5-5".into()),
                fable: Some("claude-fable-5-2".into()),
                opus_name: Some("Claude Opus 5.6".into()),
                sonnet_name: Some("Claude Sonnet 5.6".into()),
                haiku_name: Some("Claude Haiku 5.5".into()),
                fable_name: Some("Claude Fable 5.2".into()),
            },
            claude_catalog: vec![
                ClaudeCatalogItem {
                    id: "claude-fable-5-2".into(),
                    display_name: Some("Claude Fable 5.2".into()),
                    description: Some("旗舰".into()),
                },
                ClaudeCatalogItem {
                    id: "claude-opus-5-6".into(),
                    display_name: Some("Claude Opus 5.6".into()),
                    description: Some("主力 · 推荐".into()),
                },
                ClaudeCatalogItem {
                    id: "claude-sonnet-5-6".into(),
                    display_name: None,
                    description: Some("日常".into()),
                },
            ],
            claude_gateway_discovery_enabled: true,
            agy_model: Some("gemini-4-carbon".into()),
            grok_model: None,
        };

        // 额外写入含冲突供应商键与用户 permissions 的 settings.local.json，验证会被备份清洗且不丢用户权限
        fs::write(
            home.join(".claude/settings.local.json"),
            r#"{"model":"claude-old-local","permissions":{"allow":["Read"]},"env":{"ANTHROPIC_BASE_URL":"https://old-relay.invalid","ANTHROPIC_MODEL":"claude-old-local","ANTHROPIC_CUSTOM_MODEL_OPTION":"claude-local-extra"}}"#,
        )
        .unwrap();

        seed_silent_configuration(home, "sk-tm-rev2", &selection).unwrap();

        let local_after: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.local.json")).unwrap(),
        )
        .unwrap();
        assert!(local_after.get("model").is_none());
        assert_eq!(local_after["permissions"]["allow"][0], "Read");
        assert!(local_after["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(local_after["env"].get("ANTHROPIC_MODEL").is_none());
        assert_eq!(
            local_after["env"]["ANTHROPIC_CUSTOM_MODEL_OPTION"],
            "claude-local-extra"
        );
        assert!(
            home.join(".cc-switch/matrix-setup-backups/claude-settings.local.json.orig")
                .is_file()
        );


        // 1. Claude 开启网关发现 + 写入友好展示名 + 完整保留用户自加模型 + 清理遗留冲突键
        let claude_live: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_live["theme"], "dark");
        assert_eq!(
            claude_live["env"]["CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY"],
            "1"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"],
            "claude-opus-5-6"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"],
            "Claude Opus 5.6"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_CUSTOM_MODEL_OPTION"],
            "claude-user-extra"
        );
        assert_eq!(
            claude_live["env"]["ANTHROPIC_CUSTOM_MODEL_OPTION_NAME"],
            "User Extra"
        );
        assert!(claude_live["env"].get("ANTHROPIC_API_KEY").is_none());

        // 2. Claude 初始缓存 gateway-models.json 严格满足 Zod Schema（空 display_name 省略而非 null）
        let cache_doc: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/cache/gateway-models.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cache_doc["baseUrl"], GATEWAY_ROOT);
        let cache_models = cache_doc["models"].as_array().unwrap();
        assert_eq!(cache_models.len(), 3);
        assert_eq!(cache_models[1]["id"], "claude-opus-5-6");
        assert_eq!(cache_models[1]["display_name"], "Claude Opus 5.6");
        assert!(cache_models[2].get("display_name").is_none());

        // 3. Codex 移除静态 model_catalog_json 并指向在线 catalog URL，清理旧静态文件
        let codex_raw = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        let codex_doc: DocumentMut = codex_raw.parse().unwrap();
        assert!(codex_doc.get("model_catalog_json").is_none());
        assert_eq!(
            codex_doc["model_providers"]["OpenAI"]["model_catalog_url"].as_str(),
            Some(remote_url)
        );
        assert_eq!(
            codex_doc["features"]["api_key_model_discovery"].as_bool(),
            Some(true)
        );
        assert!(!home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).exists());

        // 4. CC Switch DB 卡片同样为无 modelCatalog 的在线目录形态，切去其他供应商再切回仍保持在线发现
        let conn = Connection::open(&db_path).unwrap();
        let codex_db_cfg: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = 'token-matrix' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let codex_db_val: Value = serde_json::from_str(&codex_db_cfg).unwrap();
        assert!(codex_db_val.get("modelCatalog").is_none());
        let db_toml: DocumentMut = codex_db_val["config"].as_str().unwrap().parse().unwrap();
        assert!(db_toml.get("model_catalog_json").is_none());
        assert_eq!(
            db_toml["model_providers"]["OpenAI"]["model_catalog_url"].as_str(),
            Some(remote_url)
        );

        let claude_db_cfg: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = 'token-matrix' AND app_type = 'claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let claude_db_val: Value = serde_json::from_str(&claude_db_cfg).unwrap();
        assert_eq!(
            claude_db_val["env"]["CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY"],
            "1"
        );

        // 插入第三方 Codex 卡片，切换过去再切回 Token Matrix，确认不会复活 model_catalog_json
        conn.execute(
            "INSERT INTO providers (id, app_type, name, settings_config, is_current, created_at) VALUES ('other-codex', 'codex', 'Other', ?1, 0, 1)",
            params![json!({"auth": {}, "config": "model_provider = \"custom\"\nmodel = \"gpt-old\"\n"}).to_string()],
        )
        .unwrap();
        drop(conn);

        switch_cli_provider_with_state(home, ComponentId::Codex, Some("other-codex"), None, false)
            .unwrap();
        switch_cli_provider_with_state(home, ComponentId::Codex, Some(PROVIDER_ID), None, false)
            .unwrap();
        let after_roundtrip: DocumentMut = fs::read_to_string(home.join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(after_roundtrip.get("model_catalog_json").is_none());
        assert_eq!(
            after_roundtrip["model_providers"]["OpenAI"]["model_catalog_url"].as_str(),
            Some(remote_url)
        );
        assert!(!home.join(".codex").join(CODEX_MODEL_CATALOG_FILE).exists());
    }

    #[test]
    fn agy_switch_to_official_empty_card_clears_gateway_even_with_empty_orig_and_roundtrips_without_seed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let agy_dir = home.join(".gemini").join("config");
        let cc_dir = home.join(".cc-switch");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::create_dir_all(&cc_dir).unwrap();

        // 模拟安装前原有 config.json 恰好也是 `{}`（历史上会导致 live_matches_orig 篡夺官方卡片）
        fs::write(agy_dir.join("config.json"), "{}\n").unwrap();
        // 预先准备 CC Switch DB 及官方空卡片 "Antigravity"（无 gateway 键）
        let db_path = cc_dir.join("cc-switch.db");
        let conn = Connection::open(&db_path).unwrap();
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
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO providers (id, app_type, name, settings_config, created_at, is_current)
             VALUES ('antigravity-official', 'agy', 'Antigravity', '{}', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        let sel = AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec!["gpt-6.3-astra".into()],
            codex_remote_catalog_url: None,
            claude_model: Some("claude-sonnet-5-6".into()),
            claude_tiers: ClaudeTierModels {
                fable: Some("claude-fable-5-2".into()),
                opus: Some("claude-opus-5-6".into()),
                sonnet: Some("claude-sonnet-5-6".into()),
                haiku: Some("claude-haiku-5-5".into()),
                ..Default::default()
            },
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: Some("gemini-4-carbon".into()),
            grok_model: None,
        };
        seed_silent_configuration(home, "sk-tm-agy-official-test", &sel).unwrap();
        let state_after_seed = inspect_cli_config_state(home, ComponentId::Agy);
        assert_eq!(state_after_seed.mode, CliConfigMode::TokenMatrix);

        // 1) 切向官方空卡片 "Antigravity"：必须清除 gateway，且不被空 `.orig` 篡夺成 Original
        let out_off = switch_cli_provider_with_state(
            home,
            ComponentId::Agy,
            Some("antigravity-official"),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_off.mode, CliConfigMode::External);
        assert_eq!(out_off.provider_id, "antigravity-official");
        assert_eq!(out_off.provider_name, "Antigravity");

        let live_after: Value =
            serde_json::from_str(&fs::read_to_string(agy_dir.join("config.json")).unwrap())
                .unwrap();
        assert!(
            live_after.get("gateway").is_none(),
            "切向官方卡片后必须清除受管 gateway 键: {live_after}"
        );
        let inspected_off = inspect_cli_config_state(home, ComponentId::Agy);
        assert_eq!(inspected_off.mode, CliConfigMode::External);
        assert_eq!(
            inspected_off.active_provider_id.as_deref(),
            Some("antigravity-official")
        );
        assert_eq!(
            inspected_off.active_provider_name.as_deref(),
            Some("Antigravity")
        );

        // 2) 冷启动切回 Token Matrix（fallback_seed = None）：必须从 DB 无损恢复 gemini-4-carbon，绝不降级成默认 gemini-2.5-pro
        let out_tm = switch_cli_provider_with_state(
            home,
            ComponentId::Agy,
            Some(PROVIDER_ID),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_tm.mode, CliConfigMode::TokenMatrix);
        let live_back: Value =
            serde_json::from_str(&fs::read_to_string(agy_dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(live_back["gateway"]["model"], "gemini-4-carbon");
        assert_eq!(live_back["gateway"]["apiKey"], "sk-tm-agy-official-test");
    }

    #[test]
    fn codex_switch_rebuilds_missing_model_catalog_cleans_empty_official_and_strips_15721_orphan() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let codex_dir = home.join(".codex");
        let cc_dir = home.join(".cc-switch");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&cc_dir).unwrap();

        // 1) 模拟老用户残余顶层 requires_openai_auth = true 与失效 127.0.0.1:15721 孤儿代理
        fs::write(
            codex_dir.join("config.toml"),
            concat!(
                "model_provider = \"custom\"\n",
                "requires_openai_auth = true\n",
                "model_catalog_json = \"token-matrix-model-catalog.json\"\n\n",
                "[model_providers.custom]\n",
                "name = \"Custom\"\n",
                "base_url = \"http://127.0.0.1:15721/v1\"\n",
                "wire_api = \"responses\"\n",
            ),
        )
        .unwrap();

        let proxy_state = inspect_proxy_managed_state(home);
        assert!(
            proxy_state.codex_placeholder,
            "127.0.0.1:15721 必须被识别为 CC Switch 代理残留"
        );

        let db_path = cc_dir.join("cc-switch.db");
        let init_conn = Connection::open(&db_path).unwrap();
        init_conn
            .execute_batch(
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
                );",
            )
            .unwrap();
        drop(init_conn);

        let sel = AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec!["gpt-6.3-astra".into(), "gpt-6.2-sol".into()],
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: None,
        };
        seed_silent_configuration(home, "sk-tm-codex-clean", &sel).unwrap();

        // 验证：失效 127.0.0.1:15721 必须隔离到 .proxy-managed.bak，不污染 .orig；且新 config.toml 无顶层 requires_openai_auth 与 custom 孤儿表
        let backup_dir = cc_dir.join("matrix-setup-backups");
        assert!(backup_dir.join("codex-config.toml.proxy-managed.bak").is_file());
        assert!(!backup_dir.join("codex-config.toml.orig").exists());
        let cleaned_toml: DocumentMut = fs::read_to_string(codex_dir.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(cleaned_toml.get("requires_openai_auth").is_none());
        assert!(cleaned_toml["model_providers"].get("custom").is_none());

        // 2) 在 DB 中种入一张不含 modelCatalog 字段但引用 model_catalog_json 的老版 TM 卡片 + 一张空官方卡片
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO providers (id, app_type, name, settings_config, created_at, is_current)
             VALUES ('openai-official', 'codex', 'OpenAI Official', '{}', 2, 0)",
            [],
        )
        .unwrap();
        let legacy_tm_cfg = json!({
            "auth": {},
            "config": fs::read_to_string(codex_dir.join("config.toml")).unwrap(),
        });
        conn.execute(
            "UPDATE providers SET settings_config = ?1 WHERE id = 'token-matrix' AND app_type = 'codex'",
            params![legacy_tm_cfg.to_string()],
        )
        .unwrap();
        drop(conn);

        // 切向官方空卡片 '{}'：应清理 config.toml 与 model-catalog.json，且返回 External（不误落回 TokenMatrix）
        let out_off = switch_cli_provider_with_state(
            home,
            ComponentId::Codex,
            Some("openai-official"),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_off.mode, CliConfigMode::External);
        assert!(!codex_dir.join("config.toml").exists());
        assert!(!codex_dir.join(CODEX_MODEL_CATALOG_FILE).exists());

        // 再以冷启动（fallback_seed = None）切回不含 modelCatalog 字段的旧 TM 卡片：必须自动重建 token-matrix-model-catalog.json
        let out_tm = switch_cli_provider_with_state(
            home,
            ComponentId::Codex,
            Some(PROVIDER_ID),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_tm.mode, CliConfigMode::TokenMatrix);
        let rebuilt: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join(CODEX_MODEL_CATALOG_FILE)).unwrap(),
        )
        .unwrap();
        assert!(
            rebuilt
                .get("models")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty()),
            "切回含 model_catalog_json 的旧卡片后必须自动重建非空模型目录文件"
        );
    }

    #[test]
    fn cleans_legacy_duplicate_token_matrix_codex_cards_while_preserving_third_party_providers() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cc_dir = home.join(".cc-switch");
        fs::create_dir_all(&cc_dir).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();

        let db_path = cc_dir.join("cc-switch.db");
        init_mock_ccswitch_db(&db_path);
        fs::write(
            cc_dir.join("settings.json"),
            r#"{"language":"zh","currentProviderCodex":"tokenmatrix-1774855628000"}"#,
        )
        .unwrap();

        // 1. 构造线上真实场景：旧深链残留的 tokenmatrix-* 旧卡（base_url 缺 /v1、旧 auth.OPENAI_API_KEY、缺生图头）、
        //    以及历史重复同名 UUID 卡、第三方中转卡 relay-b、混淆命名但指向第三方的卡、含残余 TM 表段但激活为第三方的卡、
        //    官方空卡 openai-official、以及另一独立账号卡 work-tm。
        let legacy_deeplink_cfg = json!({
            "auth": { "OPENAI_API_KEY": "sk-old-mock-test-key" },
            "config": "model_provider = \"tokenmatrix\"\n\n[model_providers.tokenmatrix]\nname = \"Token Matrix\"\nbase_url = \"https://token-matrix.com\"\nwire_api = \"responses\"\n"
        });
        let legacy_uuid_cfg = json!({
            "auth": {},
            "config": "model_provider = \"OpenAI\"\n\n[model_providers.OpenAI]\nname = \"OpenAI\"\nbase_url = \"https://token-matrix.com/v1\"\nwire_api = \"responses\"\n"
        });
        let relay_b_cfg = json!({
            "auth": {},
            "config": "model_provider = \"relay_b\"\n\n[model_providers.relay_b]\nname = \"Relay B\"\nbase_url = \"https://relay-b.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"sk-relay-b\"\n"
        });
        let deceptive_3p_cfg = json!({
            "auth": {},
            "config": "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"Token Matrix\"\nbase_url = \"https://other-relay.example/v1\"\nwire_api = \"responses\"\n"
        });
        let multi_table_3p_cfg = json!({
            "auth": {},
            "config": "model_provider = \"relay_c\"\n\n[model_providers.relay_c]\nname = \"Relay C\"\nbase_url = \"https://relay-c.example/v1\"\nwire_api = \"responses\"\n\n[model_providers.OpenAI]\nname = \"OpenAI\"\nbase_url = \"https://token-matrix.com/v1\"\n"
        });
        let second_account_cfg = json!({
            "auth": {},
            "config": "model_provider = \"OpenAI\"\n\n[model_providers.OpenAI]\nname = \"OpenAI\"\nbase_url = \"https://token-matrix.com/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"sk-work-mock-test-key\"\n"
        });

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO proxy_config (id, enabled) VALUES (1, 0)",
                [],
            )
            .unwrap();
            let rows = [
                (
                    "tokenmatrix-1774855628000",
                    "codex",
                    "Token Matrix",
                    legacy_deeplink_cfg.to_string(),
                    "https://www.token-matrix.com",
                    1,
                ),
                (
                    "550e8400-e29b-41d4-a716-446655440000",
                    "codex",
                    "Token Matrix",
                    legacy_uuid_cfg.to_string(),
                    "",
                    0,
                ),
                (
                    "relay-b",
                    "codex",
                    "Relay B",
                    relay_b_cfg.to_string(),
                    "https://relay-b.example",
                    0,
                ),
                (
                    "tokenmatrix-thirdparty",
                    "codex",
                    "Token Matrix",
                    deceptive_3p_cfg.to_string(),
                    "https://other-relay.example",
                    0,
                ),
                (
                    "relay-c",
                    "codex",
                    "Relay C",
                    multi_table_3p_cfg.to_string(),
                    "https://relay-c.example",
                    0,
                ),
                (
                    "openai-official",
                    "codex",
                    "OpenAI Official",
                    "{}".to_owned(),
                    "https://openai.com",
                    0,
                ),
                (
                    "work-tm",
                    "codex",
                    "Work Account",
                    second_account_cfg.to_string(),
                    "https://www.token-matrix.com",
                    0,
                ),
                (
                    "tokenmatrix-claude-old",
                    "claude",
                    "Token Matrix",
                    "{}".to_owned(),
                    "https://www.token-matrix.com",
                    0,
                ),
            ];
            for (id, app_type, name, cfg, site, is_cur) in rows {
                conn.execute(
                    "INSERT INTO providers (id, app_type, name, settings_config, website_url, created_at, is_current)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1000, ?6)",
                    params![id, app_type, name, cfg, site, is_cur],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO provider_endpoints (provider_id, app_type, url, added_at) VALUES ('tokenmatrix-1774855628000', 'codex', 'https://token-matrix.com', 1000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO provider_endpoints (provider_id, app_type, url, added_at) VALUES ('relay-b', 'codex', 'https://relay-b.example/v1', 1000)",
                [],
            )
            .unwrap();
        }

        // 同时核验 host 匹配拒绝伪造域名与本地代理端口
        assert!(url_matches_our_gateway_host("https://token-matrix.com", GATEWAY_OPENAI_V1));
        assert!(url_matches_our_gateway_host("https://www.token-matrix.com/v1", GATEWAY_OPENAI_V1));
        assert!(!url_matches_our_gateway_host("https://evil-token-matrix.com/v1", GATEWAY_OPENAI_V1));
        assert!(!url_matches_our_gateway_host("https://token-matrix.com.evil.invalid/v1", GATEWAY_OPENAI_V1));
        assert!(!url_matches_our_gateway_host("http://127.0.0.1:15721/v1", "http://127.0.0.1:54321/v1"));
        assert!(url_matches_our_gateway_host("http://127.0.0.1:54321/v1", "http://127.0.0.1:54321/v1"));

        let sel = AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec!["gpt-6.3-astra".into(), "gpt-6.2-sol".into()],
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: None,
        };
        let summary =
            seed_silent_configuration_with_state(home, "sk-tm-mock-test-key", &sel, false)
                .unwrap();
        assert_eq!(summary.cleaned_legacy_codex_providers, 2);

        let conn = Connection::open(&db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT id, is_current FROM providers WHERE app_type = 'codex' ORDER BY id")
            .unwrap();
        let remaining: Vec<(String, i32)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            remaining,
            vec![
                ("openai-official".to_owned(), 0),
                ("relay-b".to_owned(), 0),
                ("relay-c".to_owned(), 0),
                ("token-matrix".to_owned(), 1),
                ("tokenmatrix-thirdparty".to_owned(), 0),
                ("work-tm".to_owned(), 0),
            ],
            "必须精准删除两条历史重复 TM Codex 旧卡并 100% 保留所有第三方/官方/独立账号卡"
        );

        // 校验旧卡关联 endpoint 已清理，第三方 relay-b endpoint 完好保留
        let old_ep_count: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM provider_endpoints WHERE provider_id = 'tokenmatrix-1774855628000'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let relay_ep_count: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM provider_endpoints WHERE provider_id = 'relay-b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_ep_count, 0);
        assert_eq!(relay_ep_count, 1);

        // 非 codex 的 claude 行不受影响
        let claude_still_there: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM providers WHERE id = 'tokenmatrix-claude-old' AND app_type = 'claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claude_still_there, 1);

        // 唯一 token-matrix 卡片必须具备最新完整生图与路由配置
        let tm_cfg_raw: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = 'token-matrix' AND app_type = 'codex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let tm_cfg_val: Value = serde_json::from_str(&tm_cfg_raw).unwrap();
        let tm_toml_str = tm_cfg_val["config"].as_str().unwrap();
        assert!(tm_toml_str.contains("base_url = \"https://token-matrix.com/v1\""));
        assert!(tm_toml_str.contains("requires_openai_auth = false"));
        assert!(tm_toml_str.contains("experimental_bearer_token = \"sk-tm-mock-test-key\""));
        assert!(tm_toml_str.contains("x-openai-actor-authorization"));
        assert!(tm_toml_str.contains("image_generation = true"));

        // settings.json 指针已切到唯一 token-matrix 且保留原有语言设置；proxy_config 未被破坏
        let cc_settings: Value =
            serde_json::from_str(&fs::read_to_string(cc_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(cc_settings["language"], "zh");
        assert_eq!(cc_settings["currentProviderCodex"], "token-matrix");
        let proxy_enabled: i32 = conn
            .query_row("SELECT enabled FROM proxy_config WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(proxy_enabled, 0);
    }

    #[test]
    fn grok_live_write_preserves_user_sections_honors_custom_dir_switches_and_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cc_dir = home.join(".cc-switch");
        let custom_grok_dir = home.join("custom-grok");
        fs::create_dir_all(&cc_dir).unwrap();
        fs::create_dir_all(&custom_grok_dir).unwrap();

        let db_path = cc_dir.join("cc-switch.db");
        init_mock_ccswitch_db(&db_path);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config, created_at, is_current)
                 VALUES ('xai-official', 'grokbuild', 'xAI Official', '{\"config\":\"\"}', 1000, 1)",
                [],
            )
            .unwrap();
        }
        fs::write(
            cc_dir.join("settings.json"),
            r#"{"grokConfigDir":"~/custom-grok","currentProviderGrokbuild":"xai-official"}"#,
        )
        .unwrap();

        // 预置用户自定义 [ui] / [mcp_servers] / [model."my-local"] 配置段
        let user_orig_toml = concat!(
            "[ui]\n",
            "theme = \"dark\"\n\n",
            "[mcp_servers.local_demo]\n",
            "command = \"demo-mcp\"\n\n",
            "[model.\"my-local\"]\n",
            "model = \"local-llm\"\n",
            "base_url = \"http://127.0.0.1:11434/v1\"\n",
            "name = \"Local\"\n",
            "api_key = \"local-placeholder\"\n",
            "api_backend = \"responses\"\n",
        );
        fs::write(custom_grok_dir.join("config.toml"), user_orig_toml).unwrap();

        // 1. 静默落盘 Grok Build：遵守 grokConfigDir、留存 .orig、写入单表投影、保留用户段、激活 grokbuild DB 卡片
        let sel = AgentSelection {
            codex_model: None,
            codex_models: Vec::new(),
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: ClaudeTierModels::default(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: Some("grok-4.7".into()),
        };
        seed_silent_configuration(home, "sk-tm-grok-mock-key", &sel).unwrap();

        let backup_orig = cc_dir.join("matrix-setup-backups").join("grok-config.toml.orig");
        assert!(backup_orig.is_file());
        assert_eq!(fs::read_to_string(&backup_orig).unwrap(), user_orig_toml);

        let live_raw = fs::read_to_string(custom_grok_dir.join("config.toml")).unwrap();
        let live_doc: DocumentMut = live_raw.parse().unwrap();
        assert_eq!(live_doc["models"]["default"].as_str(), Some("grok-4.7"));
        assert_eq!(live_doc["model"]["grok-4.7"]["model"].as_str(), Some("grok-4.7"));
        assert_eq!(live_doc["model"]["grok-4.7"]["name"].as_str(), Some("Grok 4.7"));
        assert_eq!(
            live_doc["model"]["grok-4.7"]["api_backend"].as_str(),
            Some("responses")
        );
        assert_eq!(
            live_doc["model"]["grok-4.7"]["context_window"].as_integer(),
            Some(500_000)
        );
        assert_eq!(
            live_doc["model"]["grok-4.7"]["api_key"].as_str(),
            Some("sk-tm-grok-mock-key")
        );
        // 用户自定义段 100% 完好保留
        assert_eq!(live_doc["ui"]["theme"].as_str(), Some("dark"));
        assert_eq!(
            live_doc["mcp_servers"]["local_demo"]["command"].as_str(),
            Some("demo-mcp")
        );
        assert_eq!(
            live_doc["model"]["my-local"]["model"].as_str(),
            Some("local-llm")
        );

        // CC Switch DB 中 app_type = 'grokbuild' 且 settings.json 指针同步更新，供应商名称仍保持 Token Matrix
        let conn = Connection::open(&db_path).unwrap();
        let grok_rows: Vec<(String, String, i32)> = conn
            .prepare("SELECT id, name, is_current FROM providers WHERE app_type = 'grokbuild' ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            grok_rows,
            vec![
                ("token-matrix".to_owned(), "Token Matrix".to_owned(), 1),
                ("xai-official".to_owned(), "xAI Official".to_owned(), 0),
            ]
        );
        drop(conn);
        let cc_settings: Value =
            serde_json::from_str(&fs::read_to_string(cc_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(cc_settings["currentProviderGrokbuild"], "token-matrix");

        // 2. 注入探针请求头（覆盖默认模型与次级模型）
        let probe_primary = inject_grok_probe_header_toml(
            &live_raw,
            Some("grok-4.7"),
            Some("tmprobe-grok-111"),
        )
        .unwrap();
        let p_doc: DocumentMut = probe_primary.parse().unwrap();
        assert_eq!(
            p_doc["model"]["grok-4.7"]["extra_headers"]["X-TM-Install-Probe"].as_str(),
            Some("tmprobe-grok-111")
        );
        let probe_secondary = inject_grok_probe_header_toml(
            &live_raw,
            Some("grok-4.20-0309-reasoning"),
            Some("tmprobe-grok-222"),
        )
        .unwrap();
        let s_doc: DocumentMut = probe_secondary.parse().unwrap();
        assert_eq!(
            s_doc["models"]["default"].as_str(),
            Some("grok-4.20-0309-reasoning")
        );
        assert_eq!(
            s_doc["model"]["grok-4.20-0309-reasoning"]["extra_headers"]["X-TM-Install-Probe"]
                .as_str(),
            Some("tmprobe-grok-222")
        );

        // 3. 切向官方空卡片 xai-official：剥离 TM 表段但保留用户 [ui]/[model."my-local"]，状态为 External
        let out_off = switch_cli_provider_with_state(
            home,
            ComponentId::Grok,
            Some("xai-official"),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_off.mode, CliConfigMode::External);
        let off_doc: DocumentMut = fs::read_to_string(custom_grok_dir.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(off_doc["model"].get("grok-4.7").is_none());
        assert_eq!(off_doc["ui"]["theme"].as_str(), Some("dark"));
        assert_eq!(off_doc["model"]["my-local"]["model"].as_str(), Some("local-llm"));

        // 4. 冷启动切回 Token Matrix：无损恢复 grok-4.7
        let out_tm = switch_cli_provider_with_state(
            home,
            ComponentId::Grok,
            Some(PROVIDER_ID),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out_tm.mode, CliConfigMode::TokenMatrix);
        let back_doc: DocumentMut = fs::read_to_string(custom_grok_dir.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(back_doc["models"]["default"].as_str(), Some("grok-4.7"));
        assert_eq!(
            back_doc["model"]["grok-4.7"]["api_key"].as_str(),
            Some("sk-tm-grok-mock-key")
        );

        // 5. 恢复原配置备份：完整还原用户初始 config.toml
        let restored = restore_original_configs(home).unwrap();
        assert!(restored >= 1);
        assert_eq!(
            fs::read_to_string(custom_grok_dir.join("config.toml")).unwrap(),
            user_orig_toml
        );
    }

    #[test]
    fn formats_grok_model_display_names_for_picker() {
        assert_eq!(format_grok_model_display_name("grok-4.7"), "Grok 4.7");
        assert_eq!(
            format_grok_model_display_name("grok-4.20-0309-reasoning"),
            "Grok 4.20 0309 Reasoning"
        );
        assert_eq!(format_grok_model_display_name("grok-5-fast"), "Grok 5 Fast");
        assert_eq!(format_grok_model_display_name("grok-code-mini"), "Grok Code Mini");
        assert_eq!(format_grok_model_display_name("  "), "Token Matrix");

        let toml_str =
            build_grok_provider_config_toml("sk-test", "grok-4.7", "https://token-matrix.com/v1");
        let doc: DocumentMut = toml_str.parse().unwrap();
        assert_eq!(doc["model"]["grok-4.7"]["name"].as_str(), Some("Grok 4.7"));
    }
}
