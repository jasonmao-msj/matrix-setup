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
use serde::Serialize;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const DEFAULT_ORCA_WALLET_PLUGIN_SOURCE: &str = "jasonmao-msj/token-matrix-orca-wallet";
const ORCA_CLI_TIMEOUT: Duration = Duration::from_secs(20);
const ALLOWED_PLUGIN_CAPABILITIES: &[&str] = &[
    "storage:own",
    "settings:own",
    "secrets:own",
    "notifications:show",
];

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
        if !key.ends_with(".wallet") {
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

async fn run_orca_plugin_cmd(orca_bin: &Path, args: &[&str]) -> Result<(i32, String, String), String> {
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

    let out = tokio::time::timeout(ORCA_CLI_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("执行 orca {} 超时", args.join(" ")))?
        .map_err(|e| format!("启动 orca CLI 失败: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((code, stdout, stderr))
}

/// 在安装完 Orca 后静默完成两件事（全程 best-effort，不阻断装机）：
/// 1. 换发并写入只读钱包交接凭据（首次打开 Orca 零登录）；
/// 2. 调用 `orca plugin` 启用插件系统并安装 Token Matrix 钱包插件（仅对官方源严格白名单核验后再审批）。
pub async fn setup_orca_wallet_plugin_best_effort(
    home: &Path,
    installed_orca_exe: Option<&Path>,
    site_root: &str,
    api_key: &str,
    log: &Diagnostics,
) {
    // 1. 换发只读 `wallet:read` 交接凭据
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

    // 2. 尝试通过 Orca CLI 安装并启用钱包插件
    let Some(orca_bin) = resolve_orca_cli_binary(home, installed_orca_exe) else {
        log.write_stage(
            "INFO",
            "orca.plugin",
            "未检测到独立的 orca CLI 入口，跳过自动安装钱包插件",
            Some(api_key),
        );
        return;
    };

    // 仅官方固定源允许自动审批；环境变量覆盖源绝不自动 --approve（防止环境劫持）。
    let env_override = std::env::var("TOKEN_MATRIX_ORCA_PLUGIN_SOURCE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let allow_auto_approve = env_override.is_none();
    let source = env_override.unwrap_or_else(|| DEFAULT_ORCA_WALLET_PLUGIN_SOURCE.to_owned());

    match run_orca_plugin_cmd(&orca_bin, &["plugin", "system", "on", "--json"]).await {
        Ok((0, _, _)) => {}
        Ok((code, _, stderr)) => {
            let detail = Diagnostics::excerpt(&stderr, Some(api_key), 180);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 插件宿主尚未就绪（system on exit={code}, stderr={detail}），跳过自动安装插件"),
                Some(api_key),
            );
            return;
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 Orca 插件宿主跳过: {err}"),
                Some(api_key),
            );
            return;
        }
    }

    match run_orca_plugin_cmd(&orca_bin, &["plugin", "install", &source, "--json"]).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 钱包插件已就绪 ({source})"),
                Some(api_key),
            );
        }
        Ok((3, stdout, _)) => {
            if !allow_auto_approve {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    "检测到自定义插件源覆盖，出于安全策略已禁止自动审批",
                    Some(api_key),
                );
                return;
            }
            match parse_and_verify_approval_challenge(&stdout) {
                Ok(challenge) => {
                    match run_orca_plugin_cmd(
                        &orca_bin,
                        &[
                            "plugin",
                            "install",
                            &source,
                            "--approve",
                            &challenge.fingerprint,
                            "--json",
                        ],
                    )
                    .await
                    {
                        Ok((0, _, _)) => {
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("已通过权限白名单校验并安装 Orca 钱包插件 ({source})"),
                                Some(api_key),
                            );
                        }
                        Ok((code, _, stderr)) => {
                            let detail = Diagnostics::excerpt(&stderr, Some(api_key), 180);
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("审批安装 Orca 钱包插件返回退出码 {code}（stderr={detail}，不影响 Orca 使用）"),
                                Some(api_key),
                            );
                        }
                        Err(err) => {
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("审批安装 Orca 钱包插件跳过: {err}"),
                                Some(api_key),
                            );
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
                }
            }
        }
        Ok((code, _, stderr)) => {
            let detail = Diagnostics::excerpt(&stderr, Some(api_key), 180);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("安装 Orca 钱包插件未完成（exit={code}, stderr={detail}，不影响装机）"),
                Some(api_key),
            );
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 Orca 插件安装跳过: {err}"),
                Some(api_key),
            );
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
}
