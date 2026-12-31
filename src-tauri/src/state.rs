//! 安装器本地持久化状态账本（`setup-state.json`）
//!
//! 职责：
//! 1. 记录受管生命周期三态（`Uninitialized` / `Active` / `RestoredByUser`）、最近应用的安装器版本、
//!    配置规则修订号（`applied_config_revision`）与已授权 Agent 列表（严禁写入任何明文 API Key）。
//! 2. 为 `v0.5.6` 及更早尚无 `setup-state.json` 的存量用户提供零误判冷启动反推：
//!    仅以当前生效的 Live 配置 / `cc-switch.db` 是否仍指向 Token Matrix 判定 `Active`；
//!    若均未命中但存在 `.orig` 备份，则精准判为 `RestoredByUser`，杜绝升级后把已还原用户的配置重新覆写。

use crate::bundle::ComponentId;
use crate::installer::ccswitch;
use crate::models::effective_gateway_root;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 当前安装器二进制内置的受管配置规则修订号。
/// 每当配置写入结构、环境变量块模板或 CC Switch 供应商落盘规则发生向后兼容升级时递增此常量，
/// 新版重启后会自动对处于 `Active` 态的机器执行一次非破坏性增量收敛。
/// - Rev 2：开启 Claude Code 原生网关模型发现（`CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1` + 友好档位名 +
///   预热 `cache/gateway-models.json`）与 Codex 在线目录发现。
/// - Rev 3：统一三端网关动态模型发现（Codex 切换至网关原生 `model_catalog_url = {gateway_v1}/models` 并校验精简主推门控，
///   Claude 校验精简主推门控防未配置 `client_models` 前倒灌历史模型）。
/// - Rev 4：补齐 Codex 内置生图配置门禁（`x-openai-actor-authorization` 与 `[features].image_generation = true`）
///   并精准清理 `cc-switch.db` 历史重复 Token Matrix Codex 旧卡（100% 保留第三方供应商卡）。
/// - Rev 5：接入 Grok Build CLI（`~/.grok/config.toml`、`~/.grok/bin` PATH 与 CC Switch `grokbuild` 供应商落盘），
///   并支持老用户升级安装器后平滑保留已有 CLI 复用、提示升级 CC Switch/Orca 及补齐安装 Grok Build。
/// - Rev 6：修正 Grok Build 模型显示名称为可读模型名（如 `Grok 4.7`），并自动安装与注册本地统一媒体工具 `tm-media` MCP。
pub const CURRENT_CONFIG_REVISION: u32 = 6;

const STATE_SCHEMA_VERSION: u32 = 1;
const STATE_FILE_NAME: &str = "setup-state.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ManagedLifecycle {
    #[default]
    Uninitialized,
    Active,
    RestoredByUser,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetupStateFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub managed_lifecycle: ManagedLifecycle,
    #[serde(default)]
    pub last_app_version: Option<String>,
    #[serde(default)]
    pub applied_config_revision: u32,
    #[serde(default)]
    pub key_fingerprint: Option<String>,
    #[serde(default)]
    pub last_authorized_agents: Vec<ComponentId>,
    #[serde(default)]
    pub pending_reconcile: bool,
    #[serde(default)]
    pub pending_orca_wallet_plugin: bool,
    #[serde(default)]
    pub last_wallet_plugin_version: Option<String>,
    #[serde(default)]
    pub last_install_report_key: Option<String>,
}

fn default_schema_version() -> u32 {
    STATE_SCHEMA_VERSION
}

impl Default for SetupStateFile {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            managed_lifecycle: ManagedLifecycle::Uninitialized,
            last_app_version: None,
            applied_config_revision: 0,
            key_fingerprint: None,
            last_authorized_agents: Vec::new(),
            pending_reconcile: false,
            pending_orca_wallet_plugin: false,
            last_wallet_plugin_version: None,
            last_install_report_key: None,
        }
    }
}

pub fn state_file_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(STATE_FILE_NAME)
}

/// 读取持久化状态账本；文件不存在或损坏时返回 `None`（由调用方执行安全反推或默认初始化）。
pub fn load_state(app_data_dir: &Path) -> Option<SetupStateFile> {
    let path = state_file_path(app_data_dir);
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str::<SetupStateFile>(&raw).ok()
}

/// 原子写入持久化状态账本（`fs_ops::atomic_write_bytes` 含 Windows 杀软锁重试与 `sync_all`），防断电写坏。
pub fn save_state(app_data_dir: &Path, state: &SetupStateFile) -> Result<(), String> {
    fs::create_dir_all(app_data_dir)
        .map_err(|e| format!("创建状态目录 {} 失败: {e}", app_data_dir.display()))?;
    let path = state_file_path(app_data_dir);
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("序列化 setup-state.json 失败: {e}"))?;
    crate::installer::fs_ops::atomic_write_bytes(
        &path,
        &bytes,
        crate::installer::fs_ops::WriteOptions::preserve_or_default(0o644),
    )
    .map_err(|e| format!("原子落盘 setup-state.json 失败: {e}"))?;
    Ok(())
}

/// 检测指定 `home` 下当前是否存在任何仍在活跃使用 Token Matrix 的客户端配置或 DB 供应商卡片，
/// 以及是否保留有原始备份 `.orig` 文件。
pub fn infer_initial_lifecycle(
    home_dir: &Path,
    has_key: bool,
) -> (ManagedLifecycle, Vec<ComponentId>) {
    infer_initial_lifecycle_with_gateway(home_dir, has_key, &effective_gateway_root())
}

pub fn infer_initial_lifecycle_with_gateway(
    home_dir: &Path,
    has_key: bool,
    gateway_root: &str,
) -> (ManagedLifecycle, Vec<ComponentId>) {
    if !has_key {
        return (ManagedLifecycle::Uninitialized, Vec::new());
    }

    let gw_lower = gateway_root.trim().trim_end_matches('/').to_ascii_lowercase();
    let cfg_dirs = ccswitch::resolve_ccswitch_config_dir_overrides(home_dir);
    let mut active_agents: Vec<ComponentId> = Vec::new();
    let mut has_any_orig_backup = false;

    // 1. 直接核查三大客户端真实 Live 配置文件（兼容自定义配置目录覆写，避免空目录默认态误判）
    if let Ok(raw) = fs::read_to_string(cfg_dirs.codex_dir.join("config.toml")) {
        let lower = raw.to_ascii_lowercase();
        if !lower.trim().is_empty()
            && (lower.contains(&gw_lower) || lower.contains("token_matrix"))
        {
            active_agents.push(ComponentId::Codex);
        }
    }
    if let Ok(raw) = fs::read_to_string(cfg_dirs.claude_dir.join("settings.json")) {
        let lower = raw.to_ascii_lowercase();
        if !lower.trim().is_empty() && lower.contains(&gw_lower) {
            active_agents.push(ComponentId::Claude);
        }
    }
    if let Ok(raw) = fs::read_to_string(cfg_dirs.agy_config_dir.join("config.json")) {
        let lower = raw.to_ascii_lowercase();
        if !lower.trim().is_empty() && lower.contains(&gw_lower) {
            active_agents.push(ComponentId::Agy);
        }
    }
    if let Ok(raw) = fs::read_to_string(cfg_dirs.grok_dir.join("config.toml")) {
        if ccswitch::is_grok_toml_token_matrix(&raw, &gw_lower) {
            active_agents.push(ComponentId::Grok);
        }
    }

    // 2. 若本机存在真实的 ~/.cc-switch/cc-switch.db，核查是否仍有持久化的 token-matrix 供应商卡片
    //    （注意：restore_original_configs 会从 DB 删除 id='token-matrix'，但不会删 .orig 文件）
    let db_path = home_dir.join(".cc-switch").join("cc-switch.db");
    if db_path.is_file() {
        if let Ok(conn) =
            rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT app_type FROM providers WHERE id = 'token-matrix'",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for app_type in rows.flatten() {
                        let cid = match app_type.as_str() {
                            "codex" => Some(ComponentId::Codex),
                            "claude" => Some(ComponentId::Claude),
                            "agy" | "gemini" => Some(ComponentId::Agy),
                            "grokbuild" | "grok" => Some(ComponentId::Grok),
                            _ => None,
                        };
                        if let Some(id) = cid {
                            if !active_agents.contains(&id) {
                                active_agents.push(id);
                            }
                        }
                    }
                }
            }
        }
    }

    for id in ComponentId::CLIS {
        let status = ccswitch::inspect_cli_config_state(home_dir, id);
        if status.has_original_config {
            has_any_orig_backup = true;
        }
    }

    if !active_agents.is_empty() {
        return (ManagedLifecycle::Active, active_agents);
    }

    // 未检测到任何活跃的 Token Matrix 配置或供应商卡片；
    // 若备份目录下残留首次接管前的 `.orig` 备份，说明老用户曾安装过但已主动点击「恢复原配置」。
    let backup_dir = home_dir.join(".cc-switch").join("matrix-setup-backups");
    if !has_any_orig_backup && backup_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&backup_dir) {
            has_any_orig_backup = entries.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .ends_with(".orig")
            });
        }
    }

    if has_any_orig_backup {
        (ManagedLifecycle::RestoredByUser, Vec::new())
    } else {
        (ManagedLifecycle::Uninitialized, Vec::new())
    }
}

/// 加载现有状态账本；若尚未建立（如 `v0.5.6` 老用户首次升级至此版本），自动执行冷启动无损反推并落盘。
pub fn load_or_initialize_state(
    app_data_dir: &Path,
    home_dir: &Path,
    key_fingerprint: Option<&str>,
    current_app_version: &str,
) -> SetupStateFile {
    if let Some(existing) = load_state(app_data_dir) {
        return existing;
    }
    let has_key = key_fingerprint.is_some();
    let (lifecycle, inferred_agents) = infer_initial_lifecycle(home_dir, has_key);
    let inferred = SetupStateFile {
        schema_version: STATE_SCHEMA_VERSION,
        managed_lifecycle: lifecycle,
        last_app_version: Some(current_app_version.to_owned()),
        applied_config_revision: if lifecycle == ManagedLifecycle::Active {
            // 老用户已安装过，记为基线 1（若未来版本将 CURRENT_CONFIG_REVISION 升至 >= 2，则触发增量迁移）
            1
        } else {
            0
        },
        key_fingerprint: key_fingerprint.map(str::to_owned),
        last_authorized_agents: inferred_agents,
        pending_reconcile: false,
        pending_orca_wallet_plugin: false,
        last_wallet_plugin_version: None,
        last_install_report_key: None,
    };
    let _ = save_state(app_data_dir, &inferred);
    inferred
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn saves_and_loads_setup_state_atomically_without_secrets() {
        let dir = TempDir::new().unwrap();
        let state = SetupStateFile {
            schema_version: 1,
            managed_lifecycle: ManagedLifecycle::Active,
            last_app_version: Some("0.5.7".into()),
            applied_config_revision: CURRENT_CONFIG_REVISION,
            key_fingerprint: Some("deadbeef".into()),
            last_authorized_agents: vec![ComponentId::Codex, ComponentId::Claude],
            pending_reconcile: false,
            pending_orca_wallet_plugin: true,
            last_wallet_plugin_version: Some("1.2.1".into()),
            last_install_report_key: Some("11111111-2222-4333-8444-555555555555".into()),
        };
        save_state(dir.path(), &state).unwrap();
        let loaded = load_state(dir.path()).unwrap();
        assert_eq!(loaded, state);

        // 向后兼容：旧版 setup-state.json 缺少新字段时平滑默认反序列化
        fs::write(
            state_file_path(dir.path()),
            r#"{"schemaVersion":1,"managedLifecycle":"active","appliedConfigRevision":1}"#,
        )
        .unwrap();
        let legacy = load_state(dir.path()).unwrap();
        assert!(!legacy.pending_orca_wallet_plugin);
        assert!(legacy.last_wallet_plugin_version.is_none());
        assert!(legacy.last_install_report_key.is_none());
    }

    #[test]
    fn infers_restored_by_user_when_orig_remains_but_live_no_longer_points_to_tm() {
        let home = TempDir::new().unwrap();
        // 模拟老用户点击「恢复原配置」后：.orig 仍留存，但 Live 已切回个人配置且无 token-matrix 卡片
        let backup_dir = home.path().join(".cc-switch/matrix-setup-backups");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join("claude-settings.json.orig"), "{}").unwrap();
        let claude_dir = home.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.anthropic.com"}}"#,
        )
        .unwrap();

        let (lifecycle, agents) =
            infer_initial_lifecycle_with_gateway(home.path(), true, "https://token-matrix.com");
        assert_eq!(lifecycle, ManagedLifecycle::RestoredByUser);
        assert!(agents.is_empty());
    }

    #[test]
    fn infers_active_when_live_config_points_to_token_matrix() {
        let home = TempDir::new().unwrap();
        let claude_dir = home.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://token-matrix.com"}}"#,
        )
        .unwrap();

        let (lifecycle, agents) =
            infer_initial_lifecycle_with_gateway(home.path(), true, "https://token-matrix.com");
        assert_eq!(lifecycle, ManagedLifecycle::Active);
        assert_eq!(agents, vec![ComponentId::Claude]);
    }

    #[test]
    fn infers_uninitialized_when_no_key_or_clean_machine() {
        let home = TempDir::new().unwrap();
        assert_eq!(
            infer_initial_lifecycle_with_gateway(home.path(), false, "https://token-matrix.com").0,
            ManagedLifecycle::Uninitialized
        );
        assert_eq!(
            infer_initial_lifecycle_with_gateway(home.path(), true, "https://token-matrix.com").0,
            ManagedLifecycle::Uninitialized
        );
    }

    #[test]
    fn infers_active_from_grok_config_and_grokbuild_db_and_revision_is_six() {
        assert_eq!(CURRENT_CONFIG_REVISION, 6);

        // 1. Live ~/.grok/config.toml 指向 Token Matrix 网关
        let home = TempDir::new().unwrap();
        let grok_dir = home.path().join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "[models]\ndefault = \"grok-4.7\"\n\n[model.\"grok-4.7\"]\nbase_url = \"https://token-matrix.com/v1\"\n",
        )
        .unwrap();
        let (lifecycle, agents) =
            infer_initial_lifecycle_with_gateway(home.path(), true, "https://token-matrix.com");
        assert_eq!(lifecycle, ManagedLifecycle::Active);
        assert_eq!(agents, vec![ComponentId::Grok]);

        // 2. cc-switch.db 中存在 app_type='grokbuild' 且 is_current=1 的 token-matrix 卡片
        let home_db = TempDir::new().unwrap();
        let cc_dir = home_db.path().join(".cc-switch");
        fs::create_dir_all(&cc_dir).unwrap();
        let conn = rusqlite::Connection::open(cc_dir.join("cc-switch.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE providers (
                id TEXT NOT NULL,
                app_type TEXT NOT NULL,
                is_current BOOLEAN NOT NULL DEFAULT 0,
                PRIMARY KEY (id, app_type)
            );
            INSERT INTO providers (id, app_type, is_current) VALUES ('token-matrix', 'grokbuild', 1);",
        )
        .unwrap();
        drop(conn);
        let (lifecycle_db, agents_db) =
            infer_initial_lifecycle_with_gateway(home_db.path(), true, "https://token-matrix.com");
        assert_eq!(lifecycle_db, ManagedLifecycle::Active);
        assert_eq!(agents_db, vec![ComponentId::Grok]);
    }
}
