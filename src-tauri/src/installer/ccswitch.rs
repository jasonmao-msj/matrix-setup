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

use crate::bundle::ComponentId;
use crate::models::{effective_gateway_openai_v1, effective_gateway_root};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, Item, Table, value};

pub const GATEWAY_ROOT: &str = "https://token-matrix.com";
pub const GATEWAY_OPENAI_V1: &str = "https://token-matrix.com/v1";
pub const PROXY_PLACEHOLDER: &str = "PROXY_MANAGED";
const PROVIDER_ID: &str = "token-matrix";
const PROVIDER_NAME: &str = "Token Matrix";
const PRE_INSTALL_PROVIDER_ID: &str = "pre-install-backup";
const PRE_INSTALL_PROVIDER_NAME: &str = "安装前原配置";
const CODEX_MODEL_CATALOG_FILE: &str = "token-matrix-model-catalog.json";
const DEFAULT_CODEX_CONTEXT_WINDOW: u64 = 200_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeTierModels {
    pub opus: Option<String>,
    pub sonnet: Option<String>,
    pub haiku: Option<String>,
    pub fable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcSwitchConfigDirs {
    pub claude_dir: PathBuf,
    pub codex_dir: PathBuf,
    pub agy_config_dir: PathBuf,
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

/// 读取 `~/.cc-switch/settings.json` 中的自定义客户端配置目录覆写（`claudeConfigDir` / `codexConfigDir` / `agyConfigDir`），
/// 未配置或无效时自动回落至默认 `~/.claude`、`~/.codex`、`~/.gemini/config`。
pub fn resolve_ccswitch_config_dir_overrides(home_dir: &Path) -> CcSwitchConfigDirs {
    let mut dirs = CcSwitchConfigDirs {
        claude_dir: home_dir.join(".claude"),
        codex_dir: home_dir.join(".codex"),
        agy_config_dir: home_dir.join(".gemini").join("config"),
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
    dirs
}

#[derive(Debug, Clone)]
pub struct AgentSelection {
    pub codex_model: Option<String>,
    pub codex_models: Vec<String>,
    pub claude_model: Option<String>,
    pub claude_tiers: ClaudeTierModels,
    pub agy_model: Option<String>,
}

impl Default for AgentSelection {
    fn default() -> Self {
        Self {
            codex_model: Some("gpt-5.2-codex".into()),
            codex_models: vec!["gpt-5.2-codex".into()],
            claude_model: Some("claude-sonnet-4-5".into()),
            claude_tiers: ClaudeTierModels::default(),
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliConfigCleanupSummary {
    pub restored_backup: bool,
    pub cleaned_live: bool,
    pub updated_db: bool,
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
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);

    let claude_path = cfg_dirs.claude_dir.join("settings.json");
    if let Ok(raw) = fs::read_to_string(&claude_path) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            let env = doc.get("env");
            state.claude_placeholder = json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_AUTH_TOKEN")))
                || json_str_is_proxy(env.and_then(|e| e.get("ANTHROPIC_API_KEY")));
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
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);

    // 改写 Live 配置前捕获用户原本使用的第三方配置，若 CC Switch 数据库中尚无旧配置卡片则一并入库以便随时切回
    let prior_live = capture_prior_live_configs(&cfg_dirs, &gateway_root);

    if selection.claude_model.is_some() {
        write_claude_live(
            &cfg_dirs.claude_dir,
            &backup_dir,
            api_key,
            &selection.claude_tiers,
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
        )?;
    }
    if let Some(model) = &selection.agy_model {
        write_agy_live(
            home_dir,
            &cfg_dirs.agy_config_dir,
            &backup_dir,
            api_key,
            model,
            &gateway_root,
        )?;
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let settings_path = home_dir.join(".cc-switch").join("settings.json");
    let mut updated_db = false;
    if db_path.is_file() {
        sync_existing_ccswitch_db(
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
        ("codex-config.toml", cfg_dirs.codex_dir.join("config.toml")),
        ("codex-auth.json", cfg_dirs.codex_dir.join("auth.json")),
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
        ("cc-switch-settings.json", ccswitch_settings_path.clone()),
    ];

    let mut restored_count = 0usize;
    let mut restored_ccswitch_settings = false;
    for (label, live_path) in &pairs {
        let orig_path = backup_dir.join(format!("{label}.orig"));
        if orig_path.is_file() {
            let bytes = fs::read(&orig_path)
                .map_err(|e| format!("读取备份文件 {} 失败: {e}", orig_path.display()))?;
            atomic_write_bytes(live_path, &bytes)?;
            restored_count += 1;
            if *label == "cc-switch-settings.json" {
                restored_ccswitch_settings = true;
            }
        }
    }

    // 清理安装器生成且原本不存在的 Codex 自定义模型目录文件
    let catalog_orig = backup_dir.join("codex-model-catalog.json.orig");
    let managed_catalog = cfg_dirs.codex_dir.join(CODEX_MODEL_CATALOG_FILE);
    if !catalog_orig.is_file() && managed_catalog.is_file() {
        let _ = fs::remove_file(&managed_catalog);
    }

    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    let mut restored_claude_id: Option<String> = None;
    let mut restored_codex_id: Option<String> = None;
    let mut restored_agy_id: Option<String> = None;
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
                for app_type in ["claude", "codex", "agy", "gemini"] {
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
        );
    }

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
            let auth_path = codex_dir.join("auth.json");
            let catalog_path = codex_dir.join(CODEX_MODEL_CATALOG_FILE);

            let cfg_orig = backup_dir.join("codex-config.toml.orig");
            let auth_orig = backup_dir.join("codex-auth.json.orig");
            let catalog_orig = backup_dir.join("codex-model-catalog.json.orig");

            let mut was_tm_config = false;
            if let Ok(raw) = fs::read_to_string(&cfg_path) {
                let lower = raw.to_ascii_lowercase();
                was_tm_config = lower.contains(&gw_lower)
                    || raw.contains("model_provider = \"token_matrix\"");
            }

            if cfg_orig.is_file() {
                let bytes = fs::read(&cfg_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", cfg_orig.display()))?;
                atomic_write_bytes(&cfg_path, &bytes)?;
                summary.restored_backup = true;
            } else if was_tm_config && cfg_path.is_file() {
                let _ = fs::remove_file(&cfg_path);
                summary.cleaned_live = true;
            }

            if auth_orig.is_file() {
                let bytes = fs::read(&auth_orig)
                    .map_err(|e| format!("读取备份文件 {} 失败: {e}", auth_orig.display()))?;
                atomic_write_bytes(&auth_path, &bytes)?;
                summary.restored_backup = true;
            } else if was_tm_config && auth_path.is_file() {
                let _ = fs::remove_file(&auth_path);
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
                                        "ANTHROPIC_MODEL",
                                        "ANTHROPIC_DEFAULT_OPUS_MODEL",
                                        "ANTHROPIC_DEFAULT_SONNET_MODEL",
                                        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                                        "ANTHROPIC_DEFAULT_FABLE_MODEL",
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
        _ => unreachable!(),
    }

    let app_type = match id {
        ComponentId::Codex => "codex",
        ComponentId::Claude => "claude",
        ComponentId::Agy => "agy",
        _ => unreachable!(),
    };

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
                           ORDER BY created_at DESC LIMIT 1
                         )",
                        params![app_type],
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
        match id {
            ComponentId::Claude => {
                let _ = revert_single_ccswitch_settings_pointer(
                    &ccswitch_settings_path,
                    "currentProviderClaude",
                    fallback_provider_id.as_deref(),
                );
            }
            ComponentId::Codex => {
                let _ = revert_single_ccswitch_settings_pointer(
                    &ccswitch_settings_path,
                    "currentProviderCodex",
                    fallback_provider_id.as_deref(),
                );
            }
            ComponentId::Agy => {
                let _ = revert_single_ccswitch_settings_pointer(
                    &ccswitch_settings_path,
                    "currentProviderAgy",
                    fallback_provider_id.as_deref(),
                );
            }
            _ => {}
        }
    }

    Ok(summary)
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
pub fn is_legacy_claude_provider_env_key(key: &str) -> bool {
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
) {
    // 彻底清理遗留供应商凭据、云厂商协议开关与旧模型覆写键，保留用户自定义 env（如 DISABLE_TELEMETRY / API_TIMEOUT_MS）
    map.retain(|k, _| !is_legacy_claude_provider_env_key(k));

    map.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(api_key));
    map.insert("ANTHROPIC_BASE_URL".into(), json!(gateway_root));
    // 绝不写入 ANTHROPIC_MODEL 或已废弃的 ANTHROPIC_SMALL_FAST_MODEL，
    // 避免锁死 Claude Code `/model` 并在 CC Switch 中引发单模型全档回填。
    if let Some(opus) = tiers.opus.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_OPUS_MODEL".into(), json!(opus));
    }
    if let Some(sonnet) = tiers.sonnet.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_SONNET_MODEL".into(), json!(sonnet));
    }
    if let Some(haiku) = tiers.haiku.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL".into(), json!(haiku));
    }
    if let Some(fable) = tiers.fable.as_deref().filter(|s| !s.trim().is_empty()) {
        map.insert("ANTHROPIC_DEFAULT_FABLE_MODEL".into(), json!(fable));
    }
}

fn write_claude_live(
    claude_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    tiers: &ClaudeTierModels,
    gateway_root: &str,
) -> Result<(), String> {
    let settings_path = claude_dir.join("settings.json");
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
    let root_map = doc.as_object_mut().unwrap();
    // 移除所有可能覆盖 Token Matrix 凭据/模型选择器的遗留顶层供应商键，完整保留 permissions/hooks/theme 等用户配置
    strip_legacy_claude_provider_keys(root_map);
    let env_obj = root_map.entry("env").or_insert_with(|| json!({}));
    if !env_obj.is_object() {
        *env_obj = json!({});
    }
    let map = env_obj.as_object_mut().unwrap();
    apply_claude_env_entries(map, api_key, tiers, gateway_root);

    let serialized = serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?;
    atomic_write_bytes(&settings_path, &serialized)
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
            json!({
                "additional_speed_tiers": [],
                "availability_nux": null,
                "base_instructions": "You are Codex, a coding agent. You and the user share the same workspace and collaborate to achieve the user's goals.",
                "context_window": DEFAULT_CODEX_CONTEXT_WINDOW,
                "default_reasoning_level": "high",
                "default_reasoning_summary": "none",
                "description": slug,
                "display_name": slug,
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

    // 显式强制从 ~/.codex/auth.json 读取凭证，并清理旧配置中的路由冲突项及 Codex 0.177+ 已废弃顶层键
    // 注意：DocumentMut::remove 仅移除根表顶层键，不会改动 [sandbox_workspace_write].network_access 等合法子表配置
    for conflict_key in [
        "profile",
        "base_url",
        "openai_base_url",
        "chatgpt_base_url",
        "disable_response_storage",
        "network_access",
        "windows_wsl_setup_acknowledged",
    ] {
        doc.remove(conflict_key);
    }
    doc["model_provider"] = value("token_matrix");
    doc["model"] = value(model);
    doc["model_catalog_json"] = value(CODEX_MODEL_CATALOG_FILE);
    doc["cli_auth_credentials_store"] = value("file");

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
    codex_dir: &Path,
    backup_dir: &Path,
    api_key: &str,
    model: &str,
    candidate_models: &[String],
    gateway_v1: &str,
) -> Result<(), String> {
    let config_path = codex_dir.join("config.toml");
    let auth_path = codex_dir.join("auth.json");
    let catalog_path = codex_dir.join(CODEX_MODEL_CATALOG_FILE);
    backup_once(&config_path, backup_dir, "codex-config.toml")?;
    backup_once(&auth_path, backup_dir, "codex-auth.json")?;
    backup_once(&catalog_path, backup_dir, "codex-model-catalog.json")?;

    let catalog_doc = build_codex_model_catalog_json(model, candidate_models);
    let catalog_bytes = serde_json::to_vec_pretty(&catalog_doc)
        .map_err(|e| format!("序列化 Codex 模型目录失败: {e}"))?;
    atomic_write_bytes(&catalog_path, &catalog_bytes)?;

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
    // 清除旧 ChatGPT OAuth 登录态残留，避免 Codex 将 ChatGPT access_token 发往 Token Matrix 触发 401 INVALID_API_KEY
    if let Some(map) = auth_doc.as_object_mut() {
        for stale_key in [
            "tokens",
            "last_refresh",
            "chatgpt_account_id",
            "access_token",
            "refresh_token",
            "id_token",
        ] {
            map.remove(stale_key);
        }
        map.insert("auth_mode".into(), json!("apikey"));
        map.insert("OPENAI_API_KEY".into(), json!(api_key));
    }
    let auth_bytes = serde_json::to_vec_pretty(&auth_doc)
        .map_err(|e| format!("序列化 Codex auth.json 失败: {e}"))?;
    atomic_write_bytes(&auth_path, &auth_bytes)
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
    let mut doc: Value = if settings_path.is_file() {
        let raw = fs::read_to_string(settings_path).unwrap_or_default();
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !doc.is_object() {
        doc = json!({});
    }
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
    atomic_write_bytes(&agy_path, &bytes)?;

    // 若用户先前在 `~/.gemini/antigravity-cli/settings.json` 中显式配置了 `modelProvider`（如 gemini-api-key），
    // 会覆盖 `~/.gemini/config/config.json` 的 gateway 鉴权；先做 `.orig` 备份再移除冲突键。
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

#[derive(Default)]
struct PriorLiveConfigs {
    claude_settings_json: Option<String>,
    codex_settings_json: Option<String>,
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
        && !cfg_raw.to_ascii_lowercase().contains(&gw_lower)
        && !cfg_raw.contains("model_provider = \"token_matrix\"")
    {
        let auth_val = serde_json::from_str::<Value>(&auth_raw).unwrap_or_else(|_| json!({}));
        let cfg_obj = json!({
            "auth": auth_val,
            "config": cfg_raw,
        });
        out.codex_settings_json = Some(cfg_obj.to_string());
    }

    out
}

fn preserve_prior_provider_if_untracked(
    conn: &Connection,
    app_type: &str,
    settings_json: &str,
    now_ms: i64,
) {
    let existing_other: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM providers WHERE app_type = ?1 AND id != ?2",
            params![app_type, PROVIDER_ID],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if existing_other > 0 {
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

/// 当 `~/.cc-switch/cc-switch.db` 已存在时，直接以 SQLite 事务同步供应商激活态。
fn sync_existing_ccswitch_db(
    db_path: &Path,
    api_key: &str,
    selection: &AgentSelection,
    gateway_root: &str,
    gateway_v1: &str,
    reset_orphan_proxy: bool,
    prior_live: &PriorLiveConfigs,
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
            );
            let cfg = json!({ "env": Value::Object(env_map) });
            upsert_provider_row(&conn, "claude", &cfg.to_string(), gateway_root, gateway_root, now_ms)?;
        }
        if let Some(model) = &selection.codex_model {
            if let Some(prior_codex) = &prior_live.codex_settings_json {
                preserve_prior_provider_if_untracked(&conn, "codex", prior_codex, now_ms);
            }
            let toml_str = build_codex_config_toml("", model, gateway_v1).unwrap_or_default();
            let cfg = json!({
                "auth": {
                    "auth_mode": "apikey",
                    "OPENAI_API_KEY": api_key,
                },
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
                codex_models: Vec::new(),
                claude_model: Some("claude-sonnet-4-6".into()),
                claude_tiers: ClaudeTierModels::default(),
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

        // 1. Codex auth.json 必须彻底清理 ChatGPT OAuth 残留并置为 apikey 模式
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".codex/auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["auth_mode"], "apikey");
        assert_eq!(auth["OPENAI_API_KEY"], "sk-tm-fresh-key");
        assert!(auth.get("tokens").is_none());
        assert!(auth.get("last_refresh").is_none());

        // 2. Codex config.toml 必须强制 file 凭据库、去掉冲突 profile，同时保留用户的其他段
        let cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(cfg.contains("cli_auth_credentials_store = \"file\""));
        assert!(cfg.contains("model_provider = \"token_matrix\""));
        assert!(!cfg.contains("profile = \"work\""));
        assert!(cfg.contains("code_mode = true"));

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
        assert!(codex_cfg.contains("model_provider = \"token_matrix\""));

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
            claude_model: Some("claude-sonnet-5-5".into()),
            claude_tiers: ClaudeTierModels {
                opus: Some("claude-opus-5-5".into()),
                sonnet: Some("claude-sonnet-5-5".into()),
                haiku: Some("claude-haiku-5-5".into()),
                fable: Some("claude-fable-5-1".into()),
            },
            agy_model: Some("gemini-4-carbon".into()),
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
            claude_model: Some("claude-sonnet-5-5".into()),
            claude_tiers: ClaudeTierModels {
                opus: None,
                sonnet: Some("claude-sonnet-5-5".into()),
                haiku: None,
                fable: None,
            },
            agy_model: Some("gemini-4-carbon".into()),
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
        let out = build_codex_config_toml(legacy, "gpt-6.3-astra", GATEWAY_OPENAI_V1).unwrap();
        let parsed: DocumentMut = out.parse().unwrap();

        assert!(parsed.get("disable_response_storage").is_none());
        assert!(parsed.get("network_access").is_none());
        assert!(parsed.get("windows_wsl_setup_acknowledged").is_none());
        assert_eq!(parsed["model_provider"].as_str(), Some("token_matrix"));
        assert_eq!(parsed["model"].as_str(), Some("gpt-6.3-astra"));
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
}
