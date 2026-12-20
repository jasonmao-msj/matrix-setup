//! Orca 钱包插件静默安装与首次零登录只读凭据交接模块。
//!
//! 职责：
//! 1. 在 `matrix-setup` 安装/核验完 Orca 后，通过官网 `POST /api/plugin/oauth/exchange-installer`
//!    换发一枚仅具 `wallet:read` 权限的只读凭据（`tmo_...`），原子写入
//!    `~/.token-matrix/orca-wallet-handoff.json`（Unix 强制 `0600`），供插件首次启动认领并立即转存进
//!    Orca 原生系统钥匙串（`orca.secrets`）后删除中转文件——绝不向插件传递模型 API Key。
//! 2. 尝试通过本机 `orca` CLI（优先从已装 Orca 路径相对解析，严格排除 GUI `Orca.exe`）启用插件系统并
//!    安装 `token-matrix-orca-wallet`；审批校验严格 **fail-closed**（缺 `grants`、超范围能力或非默认源均拒绝自动审批），
//!    任何网络或宿主机未运行导致的失败均只记录脱敏日志、绝不阻断装机。

use crate::diagnostics::Diagnostics;
use crate::site_config::{self, InstallerPluginToken};
use crate::update::parse_semver;
use serde::Serialize;
use serde_json::Value;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::process::Command;

pub const DEFAULT_ORCA_WALLET_PLUGIN_SOURCE: &str = "jasonmao-msj/token-matrix-orca-wallet";
pub const EMBEDDED_WALLET_PLUGIN_VERSION: &str = "1.1.1";
const ORCA_CLI_FAST_TIMEOUT: Duration = Duration::from_secs(15);
const ORCA_CLI_INSTALL_TIMEOUT: Duration = Duration::from_secs(30);
const HANDOFF_REUSE_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const ALLOWED_PLUGIN_CAPABILITIES: &[&str] = &[
    "storage:own",
    "settings:own",
    "secrets:own",
    "notifications:show",
];
const ALLOWED_WALLET_PLUGIN_KEYS: &[&str] = &["local.wallet", "jasonmao-msj.wallet"];

/// 内嵌的官方 `token-matrix-orca-wallet` v1.1.1 精简离线包（仅内嵌运行必需 8 文件）：
/// 直接以 Orca 原生 `local-path` 目录安装，彻底摆脱国内网络直连 GitHub 超时/断连问题。
const EMBEDDED_WALLET_PLUGIN_FILES: &[(&str, &[u8])] = &[
    (
        "orca-plugin.json",
        include_bytes!("../../resources/orca-wallet-plugin/orca-plugin.json"),
    ),
    (
        "tsconfig.json",
        include_bytes!("../../resources/orca-wallet-plugin/tsconfig.json"),
    ),
    (
        "assets/icon.png",
        include_bytes!("../../resources/orca-wallet-plugin/assets/icon.png"),
    ),
    (
        "src/types.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/types.ts"),
    ),
    (
        "src/handoff.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/handoff.ts"),
    ),
    (
        "src/worker.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/worker.ts"),
    ),
    (
        "src/panel.html",
        include_bytes!("../../resources/orca-wallet-plugin/src/panel.html"),
    ),
    (
        "src/node-shims.d.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/node-shims.d.ts"),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrcaWalletPluginOutcome {
    /// 本次新装或升级成功
    Installed,
    /// 本机 Orca 已安装同版本或更新版本钱包插件，无需重复操作
    AlreadyReady,
    /// Orca 桌面宿主尚未运行（已预写入只读交接凭据，待打开 Orca 后自动补装）
    HostNotReady,
    /// 无法定位 orca CLI 或执行异常（已记录脱敏日志，不阻断主流程）
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletPluginListState {
    AlreadySatisfied { plugin_key: String, version: String },
    NeedsInstallOrUpgrade,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledWalletPlugin {
    pub plugin_key: String,
    pub version: String,
    pub status: String,
    pub needs_reconsent: bool,
    pub source_kind: Option<String>,
    pub source_path: Option<String>,
}

impl InstalledWalletPlugin {
    pub fn is_healthy(&self, min_version: &str) -> bool {
        if self.needs_reconsent
            || self.status.eq_ignore_ascii_case("error")
            || self.status.eq_ignore_ascii_case("needs-approval")
        {
            return false;
        }
        match (parse_semver(&self.version), parse_semver(min_version)) {
            (Some(installed), Some(req)) => installed >= req,
            _ => false,
        }
    }

    pub fn source_points_to_dir(&self, target_dir: &Path) -> bool {
        let Some(raw) = self.source_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if normalize_path_for_compare(raw)
            == normalize_path_for_compare(&target_dir.to_string_lossy())
        {
            return true;
        }
        let cleaned = raw.strip_prefix("file://").unwrap_or(raw);
        if let (Ok(a), Ok(b)) = (std::fs::canonicalize(Path::new(cleaned)), std::fs::canonicalize(target_dir)) {
            return a == b;
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletPluginInstallAction {
    /// 已存在唯一且版本达标的健康钱包插件，无需重新安装或升级
    AlreadySatisfied {
        plugin_key: String,
        version: String,
    },
    /// `local.wallet` 已指向稳定 `current/` 目录且版本偏低/异常，原地 `orca plugin update local.wallet`
    UpdateLocalInPlace,
    /// `local.wallet` 指向历史版本号目录（如 `v1.0.0`/`v1.1.0`）或无法原地更新，先卸载再从 `current/` 安装
    ReinstallLocalFromCurrent,
    /// 尚未安装 `local.wallet`，直接从 `current/` 安装
    FreshInstallLocalFromCurrent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletPluginSyncPlan {
    /// 执行目标动作前需先卸载的旧版或重复钱包插件（如 `jasonmao-msj.wallet`）
    pub uninstall_before: Vec<String>,
    pub action: WalletPluginInstallAction,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WalletHandoffFile {
    access_token: String,
    api_origin: String,
    expires_at: String,
    key_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedApprovalChallenge {
    pub fingerprint: String,
    pub plugin_key: Option<String>,
}

fn normalize_path_for_compare(raw: &str) -> String {
    let trimmed = raw.trim().strip_prefix("file://").unwrap_or(raw.trim());
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced.trim_end_matches('/');
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped.to_owned()
    }
}

/// 返回 `~/.token-matrix/orca-wallet-handoff.json` 路径。
pub fn handoff_file_path(home: &Path) -> PathBuf {
    home.join(".token-matrix").join("orca-wallet-handoff.json")
}

/// 主动移除 `~/.token-matrix/orca-wallet-handoff.json`（退出登录或切换账号时防跨账号残留）。
pub fn remove_handoff_file(home: &Path) {
    let _ = std::fs::remove_file(handoff_file_path(home));
}

fn embedded_plugin_base_dir(home: &Path) -> PathBuf {
    home.join(".token-matrix").join("orca-wallet-plugin")
}

/// 返回 `~/.token-matrix/orca-wallet-plugin/current` 稳定内嵌离线插件释放目录。
pub fn embedded_plugin_dir_path(home: &Path) -> PathBuf {
    embedded_plugin_base_dir(home).join("current")
}

/// 清理历史版本子目录（如 `v1.0.0`、`v1.1.0`），保留稳定 `current/` 目录。
fn cleanup_legacy_embedded_plugin_dirs(home: &Path) {
    let base = embedded_plugin_base_dir(home);
    let Ok(entries) = std::fs::read_dir(&base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name == "current" {
            continue;
        }
        let is_legacy_version_dir = name
            .strip_prefix('v')
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()));
        if is_legacy_version_dir {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn atomic_replace_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建插件目录 {} 失败: {e}", parent.display()))?;
    }
    if dest.is_file() && std::fs::read(dest).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = dest.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("写入临时文件 {} 失败: {e}", tmp.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("写入临时文件 {} 失败: {e}", tmp.display()))?;
        let _ = f.sync_all();
    }

    if let Err(first_err) = std::fs::rename(&tmp, dest) {
        if dest.exists() {
            let mut replaced = false;
            let mut last_err = first_err;
            for attempt in 0..3 {
                let _ = std::fs::remove_file(dest);
                match std::fs::rename(&tmp, dest) {
                    Ok(()) => {
                        replaced = true;
                        break;
                    }
                    Err(e) => {
                        last_err = e;
                        if attempt < 2 {
                            std::thread::sleep(Duration::from_millis(80));
                        }
                    }
                }
            }
            if !replaced {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("落盘插件文件 {} 失败: {last_err}", dest.display()));
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("落盘插件文件 {} 失败: {first_err}", dest.display()));
        }
    }
    Ok(())
}

/// 将二进制内嵌的官方钱包插件释放到稳定目录 `~/.token-matrix/orca-wallet-plugin/current`（幂等、零外网），
/// 并在落盘完成后顺手清理历史 `v1.0.0`/`v1.1.0` 等版本号目录。
pub fn materialize_embedded_plugin_dir(home: &Path) -> Result<PathBuf, String> {
    let root = embedded_plugin_dir_path(home);
    std::fs::create_dir_all(&root).map_err(|e| format!("创建插件目录失败: {e}"))?;
    for &(rel, bytes) in EMBEDDED_WALLET_PLUGIN_FILES {
        let dest = root.join(rel);
        atomic_replace_file(&dest, bytes)?;
    }
    cleanup_legacy_embedded_plugin_dirs(home);
    Ok(root)
}

/// 判断本机是否已有 30 分钟内写入、且与当前 API Key 指纹严格匹配的有效一次性只读交接凭据
/// （避免启动轮询期间重复换发 token，同时在切换账号或遗留无指纹旧文件时强制拒绝复用）。
pub fn has_fresh_handoff_file(home: &Path, expected_key_fingerprint: &str) -> bool {
    let expected_fp = expected_key_fingerprint.trim();
    if expected_fp.is_empty() {
        return false;
    }
    let path = handoff_file_path(home);
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    if age > HANDOFF_REUSE_MAX_AGE {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let token_ok = val
        .get("accessToken")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("tmo_") && t.len() >= 24);
    if !token_ok {
        return false;
    }
    val.get("keyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some(expected_fp)
}

/// 解析 `orca plugin list --json` 中的全部非 dev Token Matrix 钱包插件实例（同时兼容 `jasonmao-msj.wallet` 与 `local.wallet`）。
pub fn parse_installed_wallet_plugins(stdout: &str) -> Vec<InstalledWalletPlugin> {
    let Ok(root) = serde_json::from_str::<Value>(stdout) else {
        return Vec::new();
    };
    let Some(plugins) = root
        .pointer("/result/plugins")
        .and_then(Value::as_array)
        .or_else(|| root.get("plugins").and_then(Value::as_array))
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for plugin in plugins {
        if plugin.get("isDev").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let key = plugin
            .get("pluginKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let publisher = plugin
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let is_our_wallet = ALLOWED_WALLET_PLUGIN_KEYS.contains(&key)
            || (key.ends_with(".wallet") && publisher.eq_ignore_ascii_case("jasonmao-msj"));
        if !is_our_wallet {
            continue;
        }

        let version = plugin
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let status = plugin
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let needs_reconsent = plugin
            .get("needsReconsent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_kind = plugin
            .pointer("/source/kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_path = plugin
            .pointer("/source/path")
            .or_else(|| plugin.pointer("/source/reference"))
            .or_else(|| plugin.pointer("/source/dir"))
            .or_else(|| plugin.pointer("/source/folder"))
            .or_else(|| plugin.get("sourcePath"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        out.push(InstalledWalletPlugin {
            plugin_key: key.to_owned(),
            version,
            status,
            needs_reconsent,
            source_kind,
            source_path,
        });
    }
    out
}

/// 根据本机已安装的钱包插件实例列表规划去重与升级动作：
/// - 只要同时存在 `jasonmao-msj.wallet` 与 `local.wallet`，或存在旧版/异常 `jasonmao-msj.wallet`，
///   一律先行卸载 `jasonmao-msj.wallet`，杜绝双钱包插件共存；
/// - `local.wallet` 版本偏低或异常时：若源路径已指向 `current/` 则走原地 `orca plugin update local.wallet`，
///   若仍指向历史 `v1.0.0`/`v1.1.0` 目录则走先卸载后从 `current/` 全新安装。
pub fn plan_wallet_plugin_sync(
    entries: &[InstalledWalletPlugin],
    min_version: &str,
    current_dir: &Path,
) -> WalletPluginSyncPlan {
    let local_entry = entries.iter().find(|p| p.plugin_key == "local.wallet");
    let non_local_entries: Vec<&InstalledWalletPlugin> = entries
        .iter()
        .filter(|p| p.plugin_key != "local.wallet")
        .collect();

    if let Some(local) = local_entry {
        let uninstall_before: Vec<String> = non_local_entries
            .iter()
            .map(|p| p.plugin_key.clone())
            .collect();
        let action = if local.is_healthy(min_version) {
            WalletPluginInstallAction::AlreadySatisfied {
                plugin_key: local.plugin_key.clone(),
                version: local.version.clone(),
            }
        } else if local.source_points_to_dir(current_dir) {
            WalletPluginInstallAction::UpdateLocalInPlace
        } else {
            WalletPluginInstallAction::ReinstallLocalFromCurrent
        };
        return WalletPluginSyncPlan {
            uninstall_before,
            action,
        };
    }

    if let Some(git) = non_local_entries.first() {
        if non_local_entries.len() == 1 && git.is_healthy(min_version) {
            return WalletPluginSyncPlan {
                uninstall_before: Vec::new(),
                action: WalletPluginInstallAction::AlreadySatisfied {
                    plugin_key: git.plugin_key.clone(),
                    version: git.version.clone(),
                },
            };
        }
        return WalletPluginSyncPlan {
            uninstall_before: non_local_entries
                .iter()
                .map(|p| p.plugin_key.clone())
                .collect(),
            action: WalletPluginInstallAction::FreshInstallLocalFromCurrent,
        };
    }

    WalletPluginSyncPlan {
        uninstall_before: Vec::new(),
        action: WalletPluginInstallAction::FreshInstallLocalFromCurrent,
    }
}

/// 解析 `orca plugin list --json` 输出，判断 Token Matrix 钱包插件是否已唯一安装且版本达标。
pub fn parse_installed_wallet_plugin_status(
    stdout: &str,
    min_version: &str,
) -> WalletPluginListState {
    let entries = parse_installed_wallet_plugins(stdout);
    let plan = plan_wallet_plugin_sync(&entries, min_version, Path::new(""));
    if plan.uninstall_before.is_empty() {
        if let WalletPluginInstallAction::AlreadySatisfied {
            plugin_key,
            version,
        } = plan.action
        {
            return WalletPluginListState::AlreadySatisfied {
                plugin_key,
                version,
            };
        }
    }
    WalletPluginListState::NeedsInstallOrUpgrade
}

/// 原子写入一次性只读凭据交接文件（严格拦截 `sk-` 模型 Key，仅允许 `tmo_` + `wallet:read`，并绑定非敏感 `keyFingerprint`）。
/// 兼容 Windows 覆盖已有目标文件及杀软短暂文件锁重试。
pub fn write_plugin_handoff_file(
    home: &Path,
    token: &InstallerPluginToken,
    site_root: &str,
    key_fingerprint: &str,
) -> Result<PathBuf, String> {
    let access_token = token.access_token.trim();
    if !access_token.starts_with("tmo_") || access_token.len() < 24 {
        return Err("拒绝写入非法的只读钱包凭据格式".into());
    }
    if token.scope.trim() != "wallet:read" {
        return Err(format!("拒绝写入超出只读范围的插件凭据: {}", token.scope));
    }
    let clean_fp = key_fingerprint.trim();
    if clean_fp.is_empty() {
        return Err("拒绝写入缺少密钥指纹的钱包交接凭据".into());
    }

    let dir = home.join(".token-matrix");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建交接目录失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    let dest = handoff_file_path(home);
    let tmp = dir.join(format!(".orca-wallet-handoff.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    let payload = WalletHandoffFile {
        access_token: access_token.to_owned(),
        api_origin: site_root.trim().trim_end_matches('/').to_owned(),
        expires_at: token.expires_at.trim().to_owned(),
        key_fingerprint: clean_fp.to_owned(),
    };
    let bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("序列化钱包交接凭据失败: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        let _ = f.sync_all();
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        let _ = f.sync_all();
    }

    if let Err(first_err) = std::fs::rename(&tmp, &dest) {
        if dest.exists() {
            let mut replaced = false;
            let mut last_err = first_err;
            for attempt in 0..3 {
                let _ = std::fs::remove_file(&dest);
                match std::fs::rename(&tmp, &dest) {
                    Ok(()) => {
                        replaced = true;
                        break;
                    }
                    Err(e) => {
                        last_err = e;
                        if attempt < 2 {
                            std::thread::sleep(Duration::from_millis(80));
                        }
                    }
                }
            }
            if !replaced {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("落盘钱包交接文件失败: {last_err}"));
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("落盘钱包交接文件失败: {first_err}"));
        }
    }
    Ok(dest)
}

/// 判断给定候选可执行文件是否为 Orca Electron GUI 主程序（而非 `orca` CLI），防止在 Windows 上
/// 因 NTFS 大小写不敏感误拉起 GUI `Orca.exe` 导致安装末尾卡死 20-50 秒。
pub fn is_gui_orca_binary(candidate: &Path, installed_orca_exe: Option<&Path>) -> bool {
    if let Some(gui) = installed_orca_exe {
        let ca = std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
        let cb = std::fs::canonicalize(gui).unwrap_or_else(|_| gui.to_path_buf());
        let same = if cfg!(windows) {
            ca.to_string_lossy().eq_ignore_ascii_case(&cb.to_string_lossy())
        } else {
            ca == cb
        };
        if same {
            return true;
        }
    }
    if let Some(parent) = candidate.parent() {
        // Electron GUI 根目录旁必然存在 `resources/app.asar` 或 `resources/app`；而 CLI 位于 `resources/bin/` 内。
        if parent.join("resources").join("app.asar").is_file()
            || parent.join("resources").join("app").is_dir()
        {
            return true;
        }
    }
    false
}

/// 列出当前平台可能存在 `orca` CLI 的标准路径，优先从已安装的 `Orca.exe` / `Orca.app` 相对位置解析。
pub fn orca_cli_candidates(
    home: &Path,
    local_app_data: Option<&Path>,
    installed_orca_exe: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();

    if let Some(exe) = installed_orca_exe {
        #[cfg(target_os = "macos")]
        {
            // `/path/to/Orca.app/Contents/MacOS/Orca` -> `/path/to/Orca.app/Contents/Resources/bin/orca`
            if let Some(app_bundle) = exe
                .ancestors()
                .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
            {
                out.push(app_bundle.join("Contents/Resources/bin/orca"));
            }
        }
        #[cfg(windows)]
        {
            if let Some(install_dir) = exe.parent() {
                out.push(install_dir.join("resources").join("bin").join("orca.exe"));
                out.push(install_dir.join("resources").join("bin").join("orca.cmd"));
                out.push(install_dir.join("bin").join("orca.exe"));
                out.push(install_dir.join("bin").join("orca.cmd"));
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            if let Some(install_dir) = exe.parent() {
                out.push(install_dir.join("resources").join("bin").join("orca"));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = local_app_data;
        out.push(PathBuf::from("/Applications/Orca.app/Contents/Resources/bin/orca"));
        out.push(home.join("Applications/Orca.app/Contents/Resources/bin/orca"));
        out.push(PathBuf::from("/opt/homebrew/bin/orca"));
        out.push(PathBuf::from("/usr/local/bin/orca"));
        out.push(home.join(".local/bin/orca"));
    }
    #[cfg(windows)]
    {
        if let Some(lad) = local_app_data {
            out.push(lad.join("Programs").join("Orca").join("resources").join("bin").join("orca.exe"));
            out.push(lad.join("Programs").join("Orca").join("resources").join("bin").join("orca.cmd"));
            out.push(lad.join("Programs").join("Orca").join("bin").join("orca.exe"));
            out.push(lad.join("Orca").join("resources").join("bin").join("orca.exe"));
        }
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(pf) = std::env::var(env_key) {
                let pfb = PathBuf::from(pf);
                out.push(pfb.join("Orca").join("resources").join("bin").join("orca.exe"));
                out.push(pfb.join("Orca").join("resources").join("bin").join("orca.cmd"));
            }
        }
        out.push(home.join(".local").join("bin").join("orca.exe"));
        out.push(home.join(".local").join("bin").join("orca.cmd"));
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = local_app_data;
        out.push(home.join(".local/bin/orca"));
        out.push(PathBuf::from("/usr/local/bin/orca"));
    }
    out
}

fn resolve_orca_cli_binary(home: &Path, installed_orca_exe: Option<&Path>) -> Option<PathBuf> {
    let lad = dirs::data_local_dir();
    for cand in orca_cli_candidates(home, lad.as_deref(), installed_orca_exe) {
        if cand.is_file() && !is_gui_orca_binary(&cand, installed_orca_exe) {
            return Some(cand);
        }
    }
    which_orca_cli_in_path(installed_orca_exe)
}

fn which_orca_cli_in_path(installed_orca_exe: Option<&Path>) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["orca.cmd", "orca.exe"]
    } else {
        &["orca"]
    };
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() && !is_gui_orca_binary(&cand, installed_orca_exe) {
                return Some(cand);
            }
        }
    }
    None
}

/// 严格 **fail-closed** 解析 `orca plugin install <source> --json` 退出码 3 返回的审批载荷：
/// - 必须显式包含 `grants` 对象、`execution == "trusted-worker"` 及非空 `capabilities` 数组；
/// - 每一项 capability 都必须落在 `ALLOWED_PLUGIN_CAPABILITIES` 白名单内；
/// - 若存在 `pluginKey`，必须以 `.wallet` 结尾；
/// 任何缺失或越权字段一律拒批，绝不盲目 `--approve`。
pub fn parse_and_verify_approval_challenge(stdout: &str) -> Result<VerifiedApprovalChallenge, String> {
    let root: Value =
        serde_json::from_str(stdout).map_err(|e| format!("解析 Orca 插件审批 JSON 失败: {e}"))?;
    let err_obj = root
        .get("error")
        .ok_or_else(|| "审批响应缺少 error 字段".to_owned())?;
    let code = err_obj.get("code").and_then(Value::as_str).unwrap_or("");
    if code != "approval_required" && code != "approval_stale" {
        return Err(format!("非预期 Orca 插件错误码: {code}"));
    }

    let data = err_obj
        .get("data")
        .ok_or_else(|| "审批响应缺少 error.data 字段".to_owned())?;

    let grants = data
        .get("grants")
        .or_else(|| data.pointer("/plugin/grants"))
        .ok_or_else(|| "审批响应缺少 grants 权限声明，拒绝自动审批".to_owned())?;

    let exec = grants
        .get("execution")
        .and_then(Value::as_str)
        .ok_or_else(|| "审批响应缺少 execution 执行级别声明".to_owned())?;
    if exec != "trusted-worker" {
        return Err(format!("插件执行级别不匹配: {exec}"));
    }

    let caps = grants
        .get("capabilities")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "审批响应缺少有效的 capabilities 白名单声明".to_owned())?;

    for cap in caps {
        let kind = cap
            .get("kind")
            .and_then(Value::as_str)
            .or_else(|| cap.as_str())
            .unwrap_or("");
        if kind.is_empty() || !ALLOWED_PLUGIN_CAPABILITIES.contains(&kind) {
            return Err(format!("拦截到白名单之外的插件能力申请: {kind}"));
        }
    }

    let plugin_key = data
        .get("pluginKey")
        .or_else(|| data.pointer("/plugin/pluginKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(key) = &plugin_key {
        if !ALLOWED_WALLET_PLUGIN_KEYS.contains(&key.as_str()) {
            return Err(format!("插件标识不匹配预期钱包插件: {key}"));
        }
    }

    let fingerprint = data
        .get("approvalFingerprint")
        .or_else(|| data.get("consentFingerprint"))
        .or_else(|| data.get("fingerprint"))
        .or_else(|| data.get("approve"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| extract_approve_flag(data))
        .ok_or_else(|| "审批响应未提供审批指纹".to_owned())?;

    Ok(VerifiedApprovalChallenge {
        fingerprint,
        plugin_key,
    })
}

fn extract_approve_flag(data: &Value) -> Option<String> {
    let candidates = [
        data.get("approveCommand").and_then(Value::as_str),
        data.get("command").and_then(Value::as_str),
    ];
    for cmd in candidates.into_iter().flatten() {
        let mut iter = cmd.split_whitespace();
        while let Some(tok) = iter.next() {
            if tok == "--approve" {
                if let Some(fp) = iter.next() {
                    let clean = fp.trim_matches(|c| c == '"' || c == '\'');
                    if !clean.is_empty() {
                        return Some(clean.to_owned());
                    }
                }
            }
        }
    }
    if let Some(steps) = data.get("nextSteps").and_then(Value::as_array) {
        for step in steps {
            if let Some(line) = step.as_str() {
                let mut iter = line.split_whitespace();
                while let Some(tok) = iter.next() {
                    if tok == "--approve" {
                        if let Some(fp) = iter.next() {
                            let clean = fp.trim_matches(|c| c == '"' || c == '\'' || c == '`');
                            if !clean.is_empty() {
                                return Some(clean.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn preferred_cli_detail(stdout: &str, stderr: &str, api_key: &str) -> String {
    let raw = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    Diagnostics::excerpt(raw, Some(api_key), 200)
}

async fn run_orca_plugin_cmd(
    orca_bin: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let mut cmd = if cfg!(windows)
        && orca_bin
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        let mut c = Command::new(comspec);
        c.args(["/d", "/s", "/c"]);
        c.arg(orca_bin);
        c.args(args);
        c
    } else {
        let mut c = Command::new(orca_bin);
        c.args(args);
        c
    };

    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let label = args
        .iter()
        .take(3)
        .map(|s| s.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("执行 orca {label} 超时"))?
        .map_err(|e| format!("启动 orca CLI 失败: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((code, stdout, stderr))
}

async fn ensure_handoff_file_best_effort(
    home: &Path,
    site_root: &str,
    api_key: &str,
    log: &Diagnostics,
) {
    let key_fp = crate::credential::key_fingerprint(api_key);
    if has_fresh_handoff_file(home, &key_fp) {
        return;
    }
    if let Some(token) = site_config::exchange_installer_plugin_token(site_root, api_key, log).await
    {
        match write_plugin_handoff_file(home, &token, site_root, &key_fp) {
            Ok(_) => {
                log.write_stage(
                    "INFO",
                    "orca.plugin",
                    "已落盘 Orca 钱包插件一次性只读交接凭据（首次启动后自动转存系统钥匙串并销毁）",
                    Some(api_key),
                );
            }
            Err(err) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("写入 Orca 钱包交接凭据失败（不影响装机）: {err}"),
                    Some(api_key),
                );
            }
        }
    }
}

async fn uninstall_wallet_plugin_best_effort(
    orca_bin: &Path,
    plugin_key: &str,
    api_key: &str,
    log: &Diagnostics,
) {
    let args = vec![
        OsString::from("plugin"),
        OsString::from("uninstall"),
        OsString::from(plugin_key),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(orca_bin, &args, ORCA_CLI_FAST_TIMEOUT).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("已卸载旧版或重复 Orca 钱包插件实例 ({plugin_key})"),
                Some(api_key),
            );
        }
        Ok((code, stdout, stderr)) => {
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("卸载旧版 Orca 钱包插件 {plugin_key} 返回退出码 {code}（detail={detail}）"),
                Some(api_key),
            );
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("卸载旧版 Orca 钱包插件 {plugin_key} 跳过: {err}"),
                Some(api_key),
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalUpdateOutcome {
    Updated,
    SecurityRejected,
    FailedFallbackReinstall,
}

async fn run_local_wallet_update_with_approval(
    orca_bin: &Path,
    source_label: &str,
    api_key: &str,
    log: &Diagnostics,
) -> LocalUpdateOutcome {
    let update_args = vec![
        OsString::from("plugin"),
        OsString::from("update"),
        OsString::from("local.wallet"),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(orca_bin, &update_args, ORCA_CLI_INSTALL_TIMEOUT).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 钱包插件已原地离线升级就绪 ({source_label})"),
                Some(api_key),
            );
            LocalUpdateOutcome::Updated
        }
        Ok((3, stdout, _)) => match parse_and_verify_approval_challenge(&stdout) {
            Ok(challenge) => {
                let approve_args = vec![
                    OsString::from("plugin"),
                    OsString::from("update"),
                    OsString::from("local.wallet"),
                    OsString::from("--approve"),
                    OsString::from(&challenge.fingerprint),
                    OsString::from("--json"),
                ];
                match run_orca_plugin_cmd(orca_bin, &approve_args, ORCA_CLI_INSTALL_TIMEOUT).await {
                    Ok((0, _, _)) => {
                        log.write_stage(
                            "INFO",
                            "orca.plugin",
                            format!(
                                "已通过权限白名单校验并原地升级 Orca 钱包插件 ({source_label})"
                            ),
                            Some(api_key),
                        );
                        LocalUpdateOutcome::Updated
                    }
                    Ok((code, stdout, stderr)) => {
                        let detail = preferred_cli_detail(&stdout, &stderr, api_key);
                        log.write_stage(
                            "INFO",
                            "orca.plugin",
                            format!("审批升级 local.wallet 失败（exit={code}, detail={detail}），将回退卸载重装"),
                            Some(api_key),
                        );
                        LocalUpdateOutcome::FailedFallbackReinstall
                    }
                    Err(err) => {
                        log.write_stage(
                            "INFO",
                            "orca.plugin",
                            format!("审批升级 local.wallet 异常（{err}），将回退卸载重装"),
                            Some(api_key),
                        );
                        LocalUpdateOutcome::FailedFallbackReinstall
                    }
                }
            }
            Err(reason) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("已拒绝自动审批 Orca 钱包插件升级: {reason}"),
                    Some(api_key),
                );
                LocalUpdateOutcome::SecurityRejected
            }
        },
        Ok((code, stdout, stderr)) => {
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("原地升级 local.wallet 未完成（exit={code}, detail={detail}），将回退卸载重装"),
                Some(api_key),
            );
            LocalUpdateOutcome::FailedFallbackReinstall
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 local.wallet 原地升级异常（{err}），将回退卸载重装"),
                Some(api_key),
            );
            LocalUpdateOutcome::FailedFallbackReinstall
        }
    }
}

async fn run_install_with_approval(
    orca_bin: &Path,
    source_arg: &OsString,
    source_label: &str,
    allow_auto_approve: bool,
    api_key: &str,
    log: &Diagnostics,
) -> OrcaWalletPluginOutcome {
    let install_args = vec![
        OsString::from("plugin"),
        OsString::from("install"),
        source_arg.clone(),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(orca_bin, &install_args, ORCA_CLI_INSTALL_TIMEOUT).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 钱包插件已离线静默安装就绪 ({source_label})"),
                Some(api_key),
            );
            OrcaWalletPluginOutcome::Installed
        }
        Ok((3, stdout, _)) => {
            if !allow_auto_approve {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    "检测到自定义插件源覆盖，出于安全策略已禁止自动审批",
                    Some(api_key),
                );
                return OrcaWalletPluginOutcome::Skipped;
            }
            match parse_and_verify_approval_challenge(&stdout) {
                Ok(challenge) => {
                    let approve_args = vec![
                        OsString::from("plugin"),
                        OsString::from("install"),
                        source_arg.clone(),
                        OsString::from("--approve"),
                        OsString::from(&challenge.fingerprint),
                        OsString::from("--json"),
                    ];
                    match run_orca_plugin_cmd(orca_bin, &approve_args, ORCA_CLI_INSTALL_TIMEOUT)
                        .await
                    {
                        Ok((0, _, _)) => {
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!(
                                    "已通过权限白名单校验并离线安装 Orca 钱包插件 ({source_label})"
                                ),
                                Some(api_key),
                            );
                            OrcaWalletPluginOutcome::Installed
                        }
                        Ok((code, stdout, stderr)) => {
                            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("审批安装 Orca 钱包插件返回退出码 {code}（detail={detail}，不影响 Orca 使用）"),
                                Some(api_key),
                            );
                            OrcaWalletPluginOutcome::Skipped
                        }
                        Err(err) => {
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("审批安装 Orca 钱包插件跳过: {err}"),
                                Some(api_key),
                            );
                            OrcaWalletPluginOutcome::Skipped
                        }
                    }
                }
                Err(reason) => {
                    log.write_stage(
                        "WARN",
                        "orca.plugin",
                        format!("已拒绝自动审批 Orca 钱包插件: {reason}"),
                        Some(api_key),
                    );
                    OrcaWalletPluginOutcome::Skipped
                }
            }
        }
        Ok((code, stdout, stderr)) => {
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("安装 Orca 钱包插件未完成（exit={code}, detail={detail}，不影响装机）"),
                Some(api_key),
            );
            OrcaWalletPluginOutcome::Skipped
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 Orca 插件安装跳过: {err}"),
                Some(api_key),
            );
            OrcaWalletPluginOutcome::Skipped
        }
    }
}

/// 在安装/升级或打开 Orca 后静默完成钱包插件安装/去重升级与首次零登录只读凭据交接（全程 best-effort，不阻断主流程）：
/// 1. 先探测运行中的 Orca 插件宿主并列出所有已装钱包实例（`jasonmao-msj.wallet` 与 `local.wallet`）；
/// 2. 若 Orca 尚未打开，则先落盘绑定 `keyFingerprint` 的一次性 `wallet:read` 只读凭据并返回 `HostNotReady`，由调用方监听 Orca 启动后补装；
/// 3. 默认释放内嵌离线包至稳定目录 `~/.token-matrix/orca-wallet-plugin/current`（并清理历史 `v1.0.0`/`v1.1.0` 目录），
///    对旧版或共存的 `jasonmao-msj.wallet` 自动卸载去重，对已装 `local.wallet` 优先原地 `update`（失败或源目录迁移时自动确保交接凭据并卸载重装），
///    全部审批严格 fail-closed 核验 `grants` 权限白名单。
pub async fn setup_orca_wallet_plugin_best_effort(
    home: &Path,
    installed_orca_exe: Option<&Path>,
    site_root: &str,
    api_key: &str,
    log: &Diagnostics,
) -> OrcaWalletPluginOutcome {
    let Some(orca_bin) = resolve_orca_cli_binary(home, installed_orca_exe) else {
        ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
        log.write_stage(
            "INFO",
            "orca.plugin",
            "未检测到独立的 orca CLI 入口，跳过自动安装钱包插件",
            Some(api_key),
        );
        return OrcaWalletPluginOutcome::Skipped;
    };

    let sys_args: Vec<OsString> = ["plugin", "system", "on", "--json"]
        .into_iter()
        .map(OsString::from)
        .collect();
    match run_orca_plugin_cmd(&orca_bin, &sys_args, ORCA_CLI_FAST_TIMEOUT).await {
        Ok((0, _, _)) => {}
        Ok((code, stdout, stderr)) => {
            ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 尚未启动或插件宿主未就绪（system on exit={code}, detail={detail}），待打开 Orca 后自动补装钱包插件"),
                Some(api_key),
            );
            return OrcaWalletPluginOutcome::HostNotReady;
        }
        Err(err) => {
            ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 Orca 插件宿主暂未就绪: {err}"),
                Some(api_key),
            );
            return OrcaWalletPluginOutcome::HostNotReady;
        }
    }

    let current_dir = embedded_plugin_dir_path(home);
    let list_args: Vec<OsString> = ["plugin", "list", "--json"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let entries = match run_orca_plugin_cmd(&orca_bin, &list_args, ORCA_CLI_FAST_TIMEOUT).await {
        Ok((0, stdout, _)) => parse_installed_wallet_plugins(&stdout),
        _ => Vec::new(),
    };
    let plan = plan_wallet_plugin_sync(&entries, EMBEDDED_WALLET_PLUGIN_VERSION, &current_dir);

    // 先清理所有过时或共存的旧版 `jasonmao-msj.wallet`，杜绝双钱包插件共存
    for legacy_key in &plan.uninstall_before {
        uninstall_wallet_plugin_best_effort(&orca_bin, legacy_key, api_key, log).await;
    }

    if let WalletPluginInstallAction::AlreadySatisfied {
        plugin_key,
        version,
    } = plan.action
    {
        log.write_stage(
            "INFO",
            "orca.plugin",
            format!("已检测到 Orca 钱包插件就绪（{plugin_key} v{version}），无需重复安装"),
            Some(api_key),
        );
        return OrcaWalletPluginOutcome::AlreadyReady;
    }

    // 在真正启动或重装插件 worker 之前确保绑定当前 keyFingerprint 的一次性只读交接凭据已落盘
    ensure_handoff_file_best_effort(home, site_root, api_key, log).await;

    // 仅内置校验过的离线插件目录允许自动审批；环境变量覆盖源绝不自动 --approve（防止环境劫持）。
    let env_override = std::env::var("TOKEN_MATRIX_ORCA_PLUGIN_SOURCE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(custom) = env_override {
        let source_arg = OsString::from(&custom);
        return run_install_with_approval(&orca_bin, &source_arg, &custom, false, api_key, log)
            .await;
    }

    let dir = match materialize_embedded_plugin_dir(home) {
        Ok(dir) => dir,
        Err(err) => {
            log.write_stage(
                "WARN",
                "orca.plugin",
                format!("释放内置 Orca 钱包插件目录失败: {err}"),
                Some(api_key),
            );
            return OrcaWalletPluginOutcome::Skipped;
        }
    };
    let source_arg = dir.as_os_str().to_os_string();
    let source_label = format!("embedded-local-v{EMBEDDED_WALLET_PLUGIN_VERSION}");

    match plan.action {
        WalletPluginInstallAction::UpdateLocalInPlace => {
            match run_local_wallet_update_with_approval(&orca_bin, &source_label, api_key, log)
                .await
            {
                LocalUpdateOutcome::Updated => OrcaWalletPluginOutcome::Installed,
                LocalUpdateOutcome::SecurityRejected => OrcaWalletPluginOutcome::Skipped,
                LocalUpdateOutcome::FailedFallbackReinstall => {
                    ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
                    uninstall_wallet_plugin_best_effort(&orca_bin, "local.wallet", api_key, log)
                        .await;
                    run_install_with_approval(&orca_bin, &source_arg, &source_label, true, api_key, log)
                        .await
                }
            }
        }
        WalletPluginInstallAction::ReinstallLocalFromCurrent => {
            uninstall_wallet_plugin_best_effort(&orca_bin, "local.wallet", api_key, log).await;
            run_install_with_approval(&orca_bin, &source_arg, &source_label, true, api_key, log)
                .await
        }
        WalletPluginInstallAction::FreshInstallLocalFromCurrent => {
            run_install_with_approval(&orca_bin, &source_arg, &source_label, true, api_key, log)
                .await
        }
        WalletPluginInstallAction::AlreadySatisfied { .. } => OrcaWalletPluginOutcome::AlreadyReady,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_handoff_file_atomically_overwrites_safely_and_rejects_non_tmo_tokens() {
        let dir = tempfile::TempDir::new().unwrap();

        let fp1 = crate::credential::key_fingerprint("sk-test-account-one-123456");
        let fp2 = crate::credential::key_fingerprint("sk-test-account-two-654321");

        let bad_sk = InstallerPluginToken {
            access_token: "sk-model-secret-must-never-be-written-12345".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(dir.path(), &bad_sk, "https://www.token-matrix.com", &fp1).is_err());

        let bad_scope = InstallerPluginToken {
            access_token: "tmo_valid_prefix_but_wrong_scope_1234567890".into(),
            token_type: "Bearer".into(),
            scope: "admin:all".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(dir.path(), &bad_scope, "https://www.token-matrix.com", &fp1).is_err());

        let good1 = InstallerPluginToken {
            access_token: "tmo_readonly_token_first_1234567890abcd".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(dir.path(), &good1, "https://www.token-matrix.com", "").is_err());
        let written1 = write_plugin_handoff_file(dir.path(), &good1, "https://www.token-matrix.com/", &fp1).unwrap();
        assert_eq!(written1, handoff_file_path(dir.path()));

        // Re-running setup overwrites existing handoff file atomically on both Unix & Windows
        let good2 = InstallerPluginToken {
            access_token: "tmo_readonly_token_second_1234567890abc".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-02-19T00:00:00Z".into(),
        };
        let written2 = write_plugin_handoff_file(dir.path(), &good2, "https://www.token-matrix.com/", &fp2).unwrap();
        let body: Value = serde_json::from_str(&std::fs::read_to_string(&written2).unwrap()).unwrap();
        assert_eq!(body["accessToken"], "tmo_readonly_token_second_1234567890abc");
        assert_eq!(body["apiOrigin"], "https://www.token-matrix.com");
        assert_eq!(body["keyFingerprint"], fp2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written2).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn approval_challenge_is_strictly_fail_closed() {
        let valid_json = r#"{
          "ok": false,
          "error": {
            "code": "approval_required",
            "data": {
              "pluginKey": "jasonmao-msj.wallet",
              "approvalFingerprint": "ap1-safe-fp-123",
              "grants": {
                "execution": "trusted-worker",
                "capabilities": [
                  { "kind": "storage:own" },
                  { "kind": "settings:own" },
                  { "kind": "secrets:own" },
                  { "kind": "notifications:show" }
                ]
              }
            }
          }
        }"#;
        let parsed = parse_and_verify_approval_challenge(valid_json).unwrap();
        assert_eq!(parsed.fingerprint, "ap1-safe-fp-123");
        assert_eq!(parsed.plugin_key.as_deref(), Some("jasonmao-msj.wallet"));

        // Embedded local-path install produces `local.wallet`, which must also pass strict allowlist
        let local_valid_json = valid_json.replace("jasonmao-msj.wallet", "local.wallet");
        let parsed_local = parse_and_verify_approval_challenge(&local_valid_json).unwrap();
        assert_eq!(parsed_local.plugin_key.as_deref(), Some("local.wallet"));

        // Arbitrary publisher ending with `.wallet` MUST now be rejected
        let spoofing_wallet = valid_json.replace("jasonmao-msj.wallet", "evil.wallet");
        assert!(parse_and_verify_approval_challenge(&spoofing_wallet).is_err());

        // Elevated capability MUST be refused
        let tampered_cap = r#"{
          "ok": false,
          "error": {
            "code": "approval_required",
            "data": {
              "approvalFingerprint": "ap1-evil-fp",
              "grants": {
                "execution": "trusted-worker",
                "capabilities": [
                  { "kind": "storage:own" },
                  { "kind": "workspace:read" }
                ]
              }
            }
          }
        }"#;
        assert!(parse_and_verify_approval_challenge(tampered_cap).is_err());

        // Missing `grants` MUST fail closed (never blindly approve!)
        let missing_grants = r#"{
          "ok": false,
          "error": {
            "code": "approval_required",
            "data": {
              "approveCommand": "orca plugin install jasonmao-msj/token-matrix-orca-wallet --approve ap1-cmd-fp"
            }
          }
        }"#;
        assert!(parse_and_verify_approval_challenge(missing_grants).is_err());

        // Unexpected pluginKey MUST be refused
        let wrong_key = r#"{
          "ok": false,
          "error": {
            "code": "approval_required",
            "data": {
              "pluginKey": "attacker.other",
              "approvalFingerprint": "ap1-fp",
              "grants": {
                "execution": "trusted-worker",
                "capabilities": [{ "kind": "storage:own" }]
              }
            }
          }
        }"#;
        assert!(parse_and_verify_approval_challenge(wrong_key).is_err());
    }

    #[test]
    fn rejects_gui_orca_binary_and_prefers_relative_cli_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let app_dir = dir.path().join("Orca");
        let res_dir = app_dir.join("resources");
        let cli_dir = res_dir.join("bin");
        std::fs::create_dir_all(&cli_dir).unwrap();
        let gui_exe = app_dir.join("Orca.exe");
        let asar = res_dir.join("app.asar");
        let cli_exe = cli_dir.join("orca.exe");
        std::fs::write(&gui_exe, b"gui").unwrap();
        std::fs::write(&asar, b"asar").unwrap();
        std::fs::write(&cli_exe, b"cli").unwrap();

        assert!(is_gui_orca_binary(&gui_exe, Some(&gui_exe)));
        assert!(is_gui_orca_binary(&gui_exe, None));
        assert!(!is_gui_orca_binary(&cli_exe, Some(&gui_exe)));

        let cands = orca_cli_candidates(dir.path(), Some(dir.path()), Some(&gui_exe));
        assert!(!cands.is_empty());
    }

    #[test]
    fn embedded_wallet_plugin_three_way_version_lockstep_and_exact_eight_files() {
        // 1) 3-way version lockstep: Rust const == embedded orca-plugin.json == embedded src/worker.ts
        let manifest_bytes = EMBEDDED_WALLET_PLUGIN_FILES
            .iter()
            .find(|(rel, _)| *rel == "orca-plugin.json")
            .map(|(_, b)| *b)
            .expect("orca-plugin.json must be embedded");
        let manifest: Value = serde_json::from_slice(manifest_bytes).unwrap();
        assert_eq!(manifest["version"], EMBEDDED_WALLET_PLUGIN_VERSION);

        let worker_bytes = EMBEDDED_WALLET_PLUGIN_FILES
            .iter()
            .find(|(rel, _)| *rel == "src/worker.ts")
            .map(|(_, b)| *b)
            .expect("src/worker.ts must be embedded");
        let worker_src = std::str::from_utf8(worker_bytes).unwrap();
        let expected_const = format!("const PLUGIN_VERSION = \"{EMBEDDED_WALLET_PLUGIN_VERSION}\";");
        assert!(
            worker_src.contains(&expected_const),
            "embedded src/worker.ts must contain {expected_const}"
        );

        // 2) Exact 8-file directory parity (no stray worker.test.ts or unbundled files)
        fn collect_rel_files(root: &Path, cur: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(cur).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_rel_files(root, &path, out);
                } else if path.is_file() {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push(rel);
                }
            }
        }
        let res_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("orca-wallet-plugin");
        let mut on_disk = Vec::new();
        collect_rel_files(&res_root, &res_root, &mut on_disk);
        on_disk.sort();

        let mut expected: Vec<String> = EMBEDDED_WALLET_PLUGIN_FILES
            .iter()
            .map(|(rel, _)| (*rel).to_owned())
            .collect();
        expected.sort();
        assert_eq!(expected.len(), 8);
        assert_eq!(
            on_disk, expected,
            "resources/orca-wallet-plugin must contain ONLY the exact 8 bundled runtime files"
        );
    }

    #[test]
    fn materializes_embedded_wallet_plugin_into_stable_current_dir_and_cleans_legacy_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join(".token-matrix").join("orca-wallet-plugin");
        let legacy_v100 = base.join("v1.0.0");
        let legacy_v110 = base.join("v1.1.0");
        let non_version_dir = base.join("custom-keep");
        std::fs::create_dir_all(&legacy_v100).unwrap();
        std::fs::create_dir_all(&legacy_v110).unwrap();
        std::fs::create_dir_all(&non_version_dir).unwrap();
        std::fs::write(legacy_v110.join("orca-plugin.json"), b"{}").unwrap();

        let extracted = materialize_embedded_plugin_dir(dir.path()).unwrap();
        assert_eq!(extracted, embedded_plugin_dir_path(dir.path()));
        assert!(extracted.ends_with(Path::new("orca-wallet-plugin").join("current")));
        assert!(!legacy_v100.exists(), "legacy v1.0.0 dir must be cleaned up");
        assert!(!legacy_v110.exists(), "legacy v1.1.0 dir must be cleaned up");
        assert!(non_version_dir.exists(), "non-versioned unrelated dirs must not be deleted");

        let manifest_raw = std::fs::read_to_string(extracted.join("orca-plugin.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(EMBEDDED_WALLET_PLUGIN_VERSION, "1.1.1");
        assert_eq!(manifest["id"], "wallet");
        assert_eq!(manifest["version"], "1.1.1");
        assert!(extracted.join("src/worker.ts").is_file());
        assert!(extracted.join("src/panel.html").is_file());
        assert!(extracted.join("assets/icon.png").is_file());

        // Idempotent second call succeeds without error
        let second = materialize_embedded_plugin_dir(dir.path()).unwrap();
        assert_eq!(second, extracted);
    }

    #[test]
    fn parses_multi_instance_wallet_plugins_and_plans_dedup_and_upgrade_actions() {
        let dir = tempfile::TempDir::new().unwrap();
        let current_dir = embedded_plugin_dir_path(dir.path());
        let current_str = current_dir.to_string_lossy().replace('\\', "/");
        let legacy_str = dir
            .path()
            .join(".token-matrix/orca-wallet-plugin/v1.1.0")
            .to_string_lossy()
            .replace('\\', "/");

        // 1) Up-to-date single git plugin -> AlreadySatisfied, no uninstall
        let git_ready = r#"{
          "ok": true,
          "result": {
            "plugins": [
              { "pluginKey": "stablyai.orca-github-vscode-theme", "version": "1.0.0", "status": "idle", "isDev": false },
              { "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "1.1.1", "status": "running", "needsReconsent": false, "isDev": false, "source": { "kind": "git", "reference": "https://github.com/jasonmao-msj/token-matrix-orca-wallet" } }
            ]
          }
        }"#;
        let p_git_ready = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(git_ready),
            EMBEDDED_WALLET_PLUGIN_VERSION,
            &current_dir,
        );
        assert_eq!(
            p_git_ready,
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::AlreadySatisfied {
                    plugin_key: "jasonmao-msj.wallet".into(),
                    version: "1.1.1".into(),
                },
            }
        );

        // 2) Legacy v1.0.0 jasonmao-msj.wallet -> uninstall jasonmao-msj.wallet before fresh install local.wallet
        let legacy_git = r#"{
          "ok": true,
          "result": {
            "plugins": [
              { "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "1.0.0", "status": "running", "isDev": false, "source": { "kind": "git" } }
            ]
          }
        }"#;
        let p_legacy_git = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(legacy_git),
            EMBEDDED_WALLET_PLUGIN_VERSION,
            &current_dir,
        );
        assert_eq!(
            p_legacy_git,
            WalletPluginSyncPlan {
                uninstall_before: vec!["jasonmao-msj.wallet".into()],
                action: WalletPluginInstallAction::FreshInstallLocalFromCurrent,
            }
        );

        // 3) Coexisting jasonmao-msj.wallet + healthy local.wallet v1.1.1 -> deduplicate jasonmao-msj.wallet, keep local.wallet
        let dual_healthy = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "1.1.0", "status": "running", "isDev": false }},
              {{ "pluginKey": "local.wallet", "version": "1.1.1", "status": "running", "isDev": false, "source": {{ "kind": "local", "reference": "{current_str}" }} }}
            ]
          }}
        }}"#
        );
        let p_dual_healthy = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(&dual_healthy),
            EMBEDDED_WALLET_PLUGIN_VERSION,
            &current_dir,
        );
        assert_eq!(
            p_dual_healthy,
            WalletPluginSyncPlan {
                uninstall_before: vec!["jasonmao-msj.wallet".into()],
                action: WalletPluginInstallAction::AlreadySatisfied {
                    plugin_key: "local.wallet".into(),
                    version: "1.1.1".into(),
                },
            }
        );
        // parse_installed_wallet_plugin_status must NOT treat dual coexistence as satisfied
        assert_eq!(
            parse_installed_wallet_plugin_status(&dual_healthy, EMBEDDED_WALLET_PLUGIN_VERSION),
            WalletPluginListState::NeedsInstallOrUpgrade
        );

        // 4) Outdated local.wallet pointing to stable `current/` -> UpdateLocalInPlace
        let local_current_old = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "local.wallet", "version": "1.1.0", "status": "running", "isDev": false, "source": {{ "kind": "local", "reference": "{current_str}" }} }}
            ]
          }}
        }}"#
        );
        let p_update_in_place = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(&local_current_old),
            EMBEDDED_WALLET_PLUGIN_VERSION,
            &current_dir,
        );
        assert_eq!(
            p_update_in_place,
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::UpdateLocalInPlace,
            }
        );

        // 5) Outdated local.wallet pointing to legacy `v1.1.0/` + coexisting git plugin -> uninstall git, then reinstall local from `current/`
        let local_legacy_dual = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "1.0.0", "status": "running", "isDev": false }},
              {{ "pluginKey": "local.wallet", "version": "1.1.0", "status": "running", "isDev": false, "source": {{ "kind": "local", "path": "{legacy_str}" }} }},
              {{ "pluginKey": "local.wallet", "version": "1.1.1", "status": "running", "isDev": true }}
            ]
          }}
        }}"#
        );
        let p_reinstall = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(&local_legacy_dual),
            EMBEDDED_WALLET_PLUGIN_VERSION,
            &current_dir,
        );
        assert_eq!(
            p_reinstall,
            WalletPluginSyncPlan {
                uninstall_before: vec!["jasonmao-msj.wallet".into()],
                action: WalletPluginInstallAction::ReinstallLocalFromCurrent,
            }
        );

        // 6) Errored local.wallet at v1.1.1 pointing to legacy path -> ReinstallLocalFromCurrent
        let errored = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "local.wallet", "version": "1.1.1", "status": "error", "isDev": false, "source": {{ "kind": "local", "reference": "{legacy_str}" }} }}
            ]
          }}
        }}"#
        );
        assert_eq!(
            parse_installed_wallet_plugin_status(&errored, EMBEDDED_WALLET_PLUGIN_VERSION),
            WalletPluginListState::NeedsInstallOrUpgrade
        );
        assert_eq!(
            plan_wallet_plugin_sync(
                &parse_installed_wallet_plugins(&errored),
                EMBEDDED_WALLET_PLUGIN_VERSION,
                &current_dir,
            ),
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::ReinstallLocalFromCurrent,
            }
        );
    }

    #[test]
    fn handoff_file_binds_key_fingerprint_and_rejects_mismatch_or_legacy_missing_fp() {
        let dir = tempfile::TempDir::new().unwrap();
        let fp_a = crate::credential::key_fingerprint("sk-account-a-1234567890");
        let fp_b = crate::credential::key_fingerprint("sk-account-b-0987654321");
        assert!(!has_fresh_handoff_file(dir.path(), &fp_a));

        let good = InstallerPluginToken {
            access_token: "tmo_fresh_handoff_token_1234567890abcd".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        write_plugin_handoff_file(dir.path(), &good, "https://www.token-matrix.com", &fp_a).unwrap();
        assert!(has_fresh_handoff_file(dir.path(), &fp_a));
        assert!(
            !has_fresh_handoff_file(dir.path(), &fp_b),
            "mismatched keyFingerprint must NOT be reused across account switch"
        );
        assert!(!has_fresh_handoff_file(dir.path(), ""));

        // Legacy handoff file missing keyFingerprint must NOT pass freshness check
        std::fs::write(
            handoff_file_path(dir.path()),
            r#"{"accessToken":"tmo_legacy_handoff_token_1234567890","apiOrigin":"https://www.token-matrix.com","expiresAt":"2027-01-19T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(
            !has_fresh_handoff_file(dir.path(), &fp_a),
            "legacy handoff missing keyFingerprint must be rejected"
        );

        // Proactive removal clears handoff file cleanly
        remove_handoff_file(dir.path());
        assert!(!handoff_file_path(dir.path()).exists());
    }
}
