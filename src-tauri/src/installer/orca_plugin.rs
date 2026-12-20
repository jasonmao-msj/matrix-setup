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
pub const EMBEDDED_WALLET_PLUGIN_VERSION: &str = "1.1.0";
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

/// 内嵌的官方 `token-matrix-orca-wallet` v1.1.0 精简离线包（仅内嵌运行必需 8 文件）：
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

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WalletHandoffFile {
    access_token: String,
    api_origin: String,
    expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedApprovalChallenge {
    pub fingerprint: String,
    pub plugin_key: Option<String>,
}

/// 返回 `~/.token-matrix/orca-wallet-handoff.json` 路径。
pub fn handoff_file_path(home: &Path) -> PathBuf {
    home.join(".token-matrix").join("orca-wallet-handoff.json")
}

/// 返回 `~/.token-matrix/orca-wallet-plugin/v<version>` 内嵌离线插件释放目录。
pub fn embedded_plugin_dir_path(home: &Path) -> PathBuf {
    home.join(".token-matrix")
        .join("orca-wallet-plugin")
        .join(format!("v{EMBEDDED_WALLET_PLUGIN_VERSION}"))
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

/// 将二进制内嵌的官方钱包插件释放到 `~/.token-matrix/orca-wallet-plugin/v1.1.0`（幂等、零外网）。
pub fn materialize_embedded_plugin_dir(home: &Path) -> Result<PathBuf, String> {
    let root = embedded_plugin_dir_path(home);
    std::fs::create_dir_all(&root).map_err(|e| format!("创建插件目录失败: {e}"))?;
    for &(rel, bytes) in EMBEDDED_WALLET_PLUGIN_FILES {
        let dest = root.join(rel);
        atomic_replace_file(&dest, bytes)?;
    }
    Ok(root)
}

/// 判断本机是否已有 30 分钟内写入的有效一次性只读交接凭据（避免启动轮询期间重复换发 token 占满配额）。
pub fn has_fresh_handoff_file(home: &Path) -> bool {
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
    val.get("accessToken")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("tmo_") && t.len() >= 24)
}

/// 解析 `orca plugin list --json` 输出，判断 Token Matrix 钱包插件是否已安装且版本达标。
/// 无论用户先前装的是 GitHub 版（`jasonmao-msj.wallet`）还是本地离线版（`local.wallet`），
/// 只要版本达标且未处于报错/重签状态就视为已就绪，避免重复安装两份钱包插件。
pub fn parse_installed_wallet_plugin_status(
    stdout: &str,
    min_version: &str,
) -> WalletPluginListState {
    let Ok(root) = serde_json::from_str::<Value>(stdout) else {
        return WalletPluginListState::NeedsInstallOrUpgrade;
    };
    let Some(plugins) = root
        .pointer("/result/plugins")
        .and_then(Value::as_array)
        .or_else(|| root.get("plugins").and_then(Value::as_array))
    else {
        return WalletPluginListState::NeedsInstallOrUpgrade;
    };

    let min_ver = parse_semver(min_version);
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

        let status = plugin
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let needs_reconsent = plugin
            .get("needsReconsent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if needs_reconsent || status.eq_ignore_ascii_case("error") || status.eq_ignore_ascii_case("needs-approval") {
            continue;
        }

        let ver_str = plugin
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let ver_ok = match (parse_semver(ver_str), &min_ver) {
            (Some(installed), Some(req)) => installed >= *req,
            _ => false,
        };
        if ver_ok {
            return WalletPluginListState::AlreadySatisfied {
                plugin_key: key.to_owned(),
                version: ver_str.to_owned(),
            };
        }
    }

    WalletPluginListState::NeedsInstallOrUpgrade
}

/// 原子写入一次性只读凭据交接文件（严格拦截 `sk-` 模型 Key，仅允许 `tmo_` + `wallet:read`）。
/// 兼容 Windows 覆盖已有目标文件及杀软短暂文件锁重试。
pub fn write_plugin_handoff_file(
    home: &Path,
    token: &InstallerPluginToken,
    site_root: &str,
) -> Result<PathBuf, String> {
    let access_token = token.access_token.trim();
    if !access_token.starts_with("tmo_") || access_token.len() < 24 {
        return Err("拒绝写入非法的只读钱包凭据格式".into());
    }
    if token.scope.trim() != "wallet:read" {
        return Err(format!("拒绝写入超出只读范围的插件凭据: {}", token.scope));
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
    if has_fresh_handoff_file(home) {
        return;
    }
    if let Some(token) = site_config::exchange_installer_plugin_token(site_root, api_key, log).await
    {
        match write_plugin_handoff_file(home, &token, site_root) {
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

/// 在安装/升级或打开 Orca 后静默完成钱包插件安装与首次零登录只读凭据交接（全程 best-effort，不阻断主流程）：
/// 1. 先探测运行中的 Orca 插件宿主并核对是否已安装（已就绪则直接幂等返回，不重复换发凭据）；
/// 2. 若 Orca 尚未打开，则先落盘一次性 `wallet:read` 只读凭据并返回 `HostNotReady`，由调用方监听 Orca 启动后补装；
/// 3. 默认使用随安装器内嵌的离线插件目录 `local-path` 安装（零 GitHub 网络依赖，国内环境秒装），
///    并严格 fail-closed 核验 `grants` 权限白名单后再自动 `--approve`。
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

    // 幂等去重：无论本机已安装 GitHub 版（jasonmao-msj.wallet）还是本地版（local.wallet），
    // 只要版本达标且状态正常即跳过，绝不重复装出双份钱包插件。
    let list_args: Vec<OsString> = ["plugin", "list", "--json"]
        .into_iter()
        .map(OsString::from)
        .collect();
    if let Ok((0, stdout, _)) =
        run_orca_plugin_cmd(&orca_bin, &list_args, ORCA_CLI_FAST_TIMEOUT).await
    {
        if let WalletPluginListState::AlreadySatisfied {
            plugin_key,
            version,
        } = parse_installed_wallet_plugin_status(&stdout, EMBEDDED_WALLET_PLUGIN_VERSION)
        {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("已检测到 Orca 钱包插件就绪（{plugin_key} v{version}），无需重复安装"),
                Some(api_key),
            );
            return OrcaWalletPluginOutcome::AlreadyReady;
        }
    }

    // 在真正启动插件 worker 之前确保一次性只读交接凭据已落盘
    ensure_handoff_file_best_effort(home, site_root, api_key, log).await;

    // 仅内置校验过的离线插件目录允许自动审批；环境变量覆盖源绝不自动 --approve（防止环境劫持）。
    let env_override = std::env::var("TOKEN_MATRIX_ORCA_PLUGIN_SOURCE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let (source_arg, source_label, allow_auto_approve) = if let Some(custom) = env_override {
        (OsString::from(&custom), custom, false)
    } else {
        match materialize_embedded_plugin_dir(home) {
            Ok(dir) => (
                dir.as_os_str().to_os_string(),
                format!("embedded-local-v{EMBEDDED_WALLET_PLUGIN_VERSION}"),
                true,
            ),
            Err(err) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("释放内置 Orca 钱包插件目录失败: {err}"),
                    Some(api_key),
                );
                return OrcaWalletPluginOutcome::Skipped;
            }
        }
    };

    let install_args = vec![
        OsString::from("plugin"),
        OsString::from("install"),
        source_arg.clone(),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(&orca_bin, &install_args, ORCA_CLI_INSTALL_TIMEOUT).await {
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
                        source_arg,
                        OsString::from("--approve"),
                        OsString::from(&challenge.fingerprint),
                        OsString::from("--json"),
                    ];
                    match run_orca_plugin_cmd(&orca_bin, &approve_args, ORCA_CLI_INSTALL_TIMEOUT)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_handoff_file_atomically_overwrites_safely_and_rejects_non_tmo_tokens() {
        let dir = tempfile::TempDir::new().unwrap();

        let bad_sk = InstallerPluginToken {
            access_token: "sk-model-secret-must-never-be-written-12345".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(dir.path(), &bad_sk, "https://www.token-matrix.com").is_err());

        let bad_scope = InstallerPluginToken {
            access_token: "tmo_valid_prefix_but_wrong_scope_1234567890".into(),
            token_type: "Bearer".into(),
            scope: "admin:all".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(dir.path(), &bad_scope, "https://www.token-matrix.com").is_err());

        let good1 = InstallerPluginToken {
            access_token: "tmo_readonly_token_first_1234567890abcd".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        let written1 = write_plugin_handoff_file(dir.path(), &good1, "https://www.token-matrix.com/").unwrap();
        assert_eq!(written1, handoff_file_path(dir.path()));

        // Re-running setup overwrites existing handoff file atomically on both Unix & Windows
        let good2 = InstallerPluginToken {
            access_token: "tmo_readonly_token_second_1234567890abc".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-02-19T00:00:00Z".into(),
        };
        let written2 = write_plugin_handoff_file(dir.path(), &good2, "https://www.token-matrix.com/").unwrap();
        let body: Value = serde_json::from_str(&std::fs::read_to_string(&written2).unwrap()).unwrap();
        assert_eq!(body["accessToken"], "tmo_readonly_token_second_1234567890abc");
        assert_eq!(body["apiOrigin"], "https://www.token-matrix.com");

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
    fn materializes_embedded_wallet_plugin_with_valid_manifest() {
        let dir = tempfile::TempDir::new().unwrap();
        let extracted = materialize_embedded_plugin_dir(dir.path()).unwrap();
        assert_eq!(extracted, embedded_plugin_dir_path(dir.path()));

        let manifest_raw = std::fs::read_to_string(extracted.join("orca-plugin.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(EMBEDDED_WALLET_PLUGIN_VERSION, "1.1.0");
        assert_eq!(manifest["id"], "wallet");
        assert_eq!(manifest["version"], "1.1.0");
        assert!(extracted.join("src/worker.ts").is_file());
        assert!(extracted.join("src/panel.html").is_file());
        assert!(extracted.join("assets/icon.png").is_file());

        // Idempotent second call succeeds without error
        let second = materialize_embedded_plugin_dir(dir.path()).unwrap();
        assert_eq!(second, extracted);
    }

    #[test]
    fn detects_existing_wallet_plugin_across_git_and_local_keys() {
        let git_installed = r#"{
          "ok": true,
          "result": {
            "plugins": [
              { "pluginKey": "stablyai.orca-github-vscode-theme", "version": "1.0.0", "status": "idle", "isDev": false },
              { "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "1.1.0", "status": "running", "needsReconsent": false, "isDev": false }
            ]
          }
        }"#;
        assert_eq!(
            parse_installed_wallet_plugin_status(git_installed, EMBEDDED_WALLET_PLUGIN_VERSION),
            WalletPluginListState::AlreadySatisfied {
                plugin_key: "jasonmao-msj.wallet".into(),
                version: "1.1.0".into(),
            }
        );

        let local_installed = r#"{
          "ok": true,
          "result": {
            "plugins": [
              { "pluginKey": "local.wallet", "publisher": "jasonmao-msj", "version": "1.1.0", "status": "running", "needsReconsent": false, "isDev": false }
            ]
          }
        }"#;
        assert_eq!(
            parse_installed_wallet_plugin_status(local_installed, EMBEDDED_WALLET_PLUGIN_VERSION),
            WalletPluginListState::AlreadySatisfied {
                plugin_key: "local.wallet".into(),
                version: "1.1.0".into(),
            }
        );

        // Older v1.0.0 or dev-only plugin must trigger upgrade to embedded v1.1.0
        let outdated = r#"{
          "ok": true,
          "result": {
            "plugins": [
              { "pluginKey": "local.wallet", "version": "1.0.0", "status": "running", "isDev": false },
              { "pluginKey": "local.wallet", "version": "1.1.0", "status": "running", "isDev": true }
            ]
          }
        }"#;
        assert_eq!(
            parse_installed_wallet_plugin_status(outdated, EMBEDDED_WALLET_PLUGIN_VERSION),
            WalletPluginListState::NeedsInstallOrUpgrade
        );

        // Errored or reconsent-required plugin must trigger repair/reinstall
        let errored = r#"{
          "ok": true,
          "result": {
            "plugins": [
              { "pluginKey": "local.wallet", "version": "1.1.0", "status": "error", "isDev": false }
            ]
          }
        }"#;
        assert_eq!(
            parse_installed_wallet_plugin_status(errored, EMBEDDED_WALLET_PLUGIN_VERSION),
            WalletPluginListState::NeedsInstallOrUpgrade
        );
    }

    #[test]
    fn recognizes_fresh_handoff_file_and_rejects_invalid_tokens() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!has_fresh_handoff_file(dir.path()));

        let good = InstallerPluginToken {
            access_token: "tmo_fresh_handoff_token_1234567890abcd".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        write_plugin_handoff_file(dir.path(), &good, "https://www.token-matrix.com").unwrap();
        assert!(has_fresh_handoff_file(dir.path()));
    }
}
