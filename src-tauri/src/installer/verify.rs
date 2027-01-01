use crate::bundle::ComponentId;
use crate::diagnostics::Diagnostics;
use crate::installer::{ccswitch, cli, env as setup_env, preflight};
use crate::models::{effective_gateway_openai_v1, effective_gateway_root};
use crate::site_config::InstallGateReport;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;
use toml_edit::DocumentMut;

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub elapsed_ms: u64,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct ProbeFailure {
    pub user_message: String,
    pub diagnostic_detail: String,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgyProbeParsed {
    response: String,
    status: Option<String>,
    finished_reason: Option<String>,
}


/// 核验已安装的 CLI 二进制能够正常作为独立子进程启动并返回版本信息。
pub async fn verify_cli_version(id: ComponentId, binary: &Path) -> Result<String, String> {
    if !binary.is_file() {
        return Err(format!("未找到 {} 可执行文件: {}", id.title(), binary.display()));
    }
    let mut cmd = Command::new(binary);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null());
    match id {
        ComponentId::Claude => {
            cmd.env("DISABLE_AUTOUPDATER", "1")
                .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        }
        ComponentId::Agy => {
            // Antigravity CLI (Go) 内部严格校验 `os.Getenv("AGY_CLI_DISABLE_AUTO_UPDATE") == "true"`
            cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        }
        ComponentId::Grok => {
            cmd.env("GROK_STORAGE_MODE", "local");
        }
        _ => {}
    }
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    // Windows Defender 首次冷扫描 ~400MB 单文件 CLI（如 claude.exe）冷启动可达 25~45s，留足 60s 避免误判超时
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| format!("{} --version 执行超时", id.title()))?
        .map_err(|e| format!("无法启动 {}: {e}", id.title()))?;

    if !out.status.success() {
        return Err(format!(
            "{} --version 退出异常 ({:?}): {}",
            id.title(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok(if text.is_empty() {
        "verified".into()
    } else {
        text
    })
}

/// 关 1（入口一致）：模拟 Orca 新开终端的真实 Shell / 注册表 PATH 解析，确认用户直接敲下命令时
/// 第一顺位命中的就是本次验收的目标可执行文件（捕获 HKLM npm / Homebrew / oh-my-zsh / 旧私有目录遮蔽）。
pub fn verify_gate1_shell_entry(
    id: ComponentId,
    expected_binary: &Path,
    home_dir: &Path,
) -> (InstallGateReport, Option<PathBuf>) {
    let resolved = setup_env::resolve_first_in_user_shell(id.as_str(), home_dir);
    let canon_expected =
        fs::canonicalize(expected_binary).unwrap_or_else(|_| expected_binary.to_path_buf());
    match resolved {
        Some(first_hit) => {
            let canon_hit =
                fs::canonicalize(&first_hit).unwrap_or_else(|_| first_hit.clone());
            let same = if cfg!(windows) {
                canon_hit
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&canon_expected.to_string_lossy())
            } else {
                canon_hit == canon_expected
            };
            if same {
                (
                    InstallGateReport {
                        gate: "entry".into(),
                        ok: true,
                        healed_by_ai: None,
                        code: None,
                        message: Some("第一顺位命中一致".into()),
                    },
                    Some(first_hit),
                )
            } else {
                (
                    InstallGateReport {
                        gate: "entry".into(),
                        ok: false,
                        healed_by_ai: None,
                        code: Some("gate1_path_shadowed".into()),
                        message: Some(format!(
                            "新终端第一顺位命中了外部 {}，而非目标 {}",
                            first_hit.display(),
                            expected_binary.display()
                        )),
                    },
                    Some(first_hit),
                )
            }
        }
        None => (
            InstallGateReport {
                gate: "entry".into(),
                ok: false,
                healed_by_ai: None,
                code: Some("gate1_entry_missing".into()),
                message: Some(format!(
                    "新终端 PATH 未解析到 `{}` 命令（目标位于 {}）",
                    id.as_str(),
                    expected_binary.display()
                )),
            },
            None,
        ),
    }
}

/// 关 2（安装形态与 Daemon 预检）：
/// - 对 Codex：必须具备完整官方本地包（`codex-package.json` 及伴生运行库），且 `--version` 与 `app-server --help` 均不报 `no complete local package`；
/// - 对 Claude / Antigravity：二进制可执行且 `--version` 退出码为 0。
pub async fn verify_gate2_integrity_and_daemon(
    id: ComponentId,
    binary: &Path,
) -> InstallGateReport {
    if id == ComponentId::Codex {
        if let Err(pkg_err) = cli::verify_codex_binary_package_integrity(binary) {
            return InstallGateReport {
                gate: "integrity".into(),
                ok: false,
                healed_by_ai: None,
                code: Some("gate2_codex_package_incomplete".into()),
                message: Some(pkg_err),
            };
        }
    }

    match verify_cli_version(id, binary).await {
        Ok(ver) => {
            if id == ComponentId::Codex {
                let mut cmd = Command::new(binary);
                cmd.args(["app-server", "--help"])
                    .stdin(std::process::Stdio::null());
                #[cfg(windows)]
                cmd.creation_flags(0x08000000);
                if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await
                {
                    let combined = format!(
                        "{} {}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    if combined
                        .to_ascii_lowercase()
                        .contains("no complete local package")
                    {
                        return InstallGateReport {
                            gate: "integrity".into(),
                            ok: false,
                            healed_by_ai: None,
                            code: Some("gate2_daemon_preflight".into()),
                            message: Some(
                                "Codex 后台服务预检报错：this CLI has no complete local package"
                                    .into(),
                            ),
                        };
                    }
                }
            }
            InstallGateReport {
                gate: "integrity".into(),
                ok: true,
                healed_by_ai: None,
                code: None,
                message: Some(if id == ComponentId::Codex {
                    format!("官方完整包就绪 ({ver})")
                } else {
                    format!("原生可执行就绪 ({ver})")
                }),
            }
        }
        Err(err) => InstallGateReport {
            gate: "integrity".into(),
            ok: false,
            healed_by_ai: None,
            code: Some(if id == ComponentId::Codex {
                "gate2_daemon_preflight".into()
            } else {
                "gate2_binary_corrupt".into()
            }),
            message: Some(err),
        },
    }
}

fn expected_config_path(id: ComponentId, home_dir: &Path) -> Option<PathBuf> {
    let dirs = ccswitch::resolve_ccswitch_config_dir_overrides(home_dir);
    match id {
        ComponentId::Codex => Some(dirs.codex_dir.join("config.toml")),
        ComponentId::Claude => Some(dirs.claude_dir.join("settings.json")),
        ComponentId::Agy => Some(dirs.agy_config_dir.join("config.json")),
        ComponentId::Grok => Some(dirs.grok_dir.join("config.toml")),
        _ => None,
    }
}

/// 仅记录代理变量名与脱敏后的 scheme+host（剔除任何用户名密码），用于排查代理差异而不泄露凭据。
fn collect_proxy_env_summary() -> String {
    let mut entries = Vec::new();
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
    ] {
        let Ok(raw) = std::env::var(name) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let safe_val = if name.eq_ignore_ascii_case("no_proxy") {
            let clipped: String = trimmed.chars().take(64).collect();
            clipped
        } else if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        } else {
            "<set>".to_owned()
        };
        entries.push(format!("{name}={safe_val}"));
    }
    if entries.is_empty() {
        "none".to_owned()
    } else {
        entries.join(",")
    }
}

fn format_probe_env_context(
    id: ComponentId,
    binary: &Path,
    model_hint: Option<&str>,
    home_dir: &Path,
    active_key: Option<&str>,
) -> String {
    let bin_safe = Diagnostics::redact(&binary.display().to_string(), active_key);
    let cfg_info = match expected_config_path(id, home_dir) {
        Some(p) => match fs::metadata(&p) {
            Ok(m) => format!("present({}B)", m.len()),
            Err(_) => "missing".to_owned(),
        },
        None => "n/a".to_owned(),
    };
    let proxy = collect_proxy_env_summary();
    let extra_env = match id {
        ComponentId::Codex => {
            let has_openai_env = std::env::var("OPENAI_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            format!(
                " env_openai_key={}",
                if has_openai_env { "set(scrubbed)" } else { "none" }
            )
        }
        ComponentId::Agy => {
            let has_mcp = home_dir
                .join(".gemini")
                .join("config")
                .join("mcp_config.json")
                .is_file();
            format!(
                " user_mcp={}",
                if has_mcp { "present(isolated)" } else { "none" }
            )
        }
        ComponentId::Grok => {
            let has_xai_env = std::env::var("XAI_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            format!(
                " env_xai_key={}",
                if has_xai_env { "set(scrubbed)" } else { "none" }
            )
        }
        _ => String::new(),
    };
    format!(
        "bin={} model={} cfg={} proxy={}{}",
        bin_safe,
        model_hint.unwrap_or("default"),
        cfg_info,
        proxy,
        extra_env
    )
}

/// 为 Antigravity 探针准备隔离的临时 HOME 目录，仅拷贝已落盘的 `config.json`，
/// 避免用户本机第三方损坏的 `mcp_config.json` 或外部插件阻塞连通性校验。
fn prepare_isolated_agy_probe_home(home_dir: &Path, probe_root: &Path) -> Result<PathBuf, String> {
    let cfg_dirs = ccswitch::resolve_ccswitch_config_dir_overrides(home_dir);
    let src_cfg = cfg_dirs.agy_config_dir.join("config.json");
    let isolated_home = probe_root.join("agy-home");
    let dst_cfg_dir = isolated_home.join(".gemini").join("config");
    fs::create_dir_all(&dst_cfg_dir)
        .map_err(|e| format!("创建 Antigravity 验证隔离目录失败: {e}"))?;
    if src_cfg.is_file() {
        fs::copy(&src_cfg, dst_cfg_dir.join("config.json"))
            .map_err(|e| format!("复制 Antigravity 配置用于验证失败: {e}"))?;
    }
    Ok(isolated_home)
}

/// 为 Codex 探针构造干净隔离的 `CODEX_HOME`：
/// 仅复制真实落盘的 `config.toml` 与 `token-matrix-model-catalog.json`，剔除用户重型 `[mcp_servers]` / `[plugins]` /
/// `[projects]` 等与网关连通性无关的配置且不带入 `auth.json`（杜绝拉起损坏的本地 MCP 脚本或经本地代理刷新 ChatGPT OAuth 导致 65s+ 超时）。
/// 同时保留全部 `model_provider` / `model_providers` / `base_url` / `experimental_bearer_token` / `http_headers`，
/// 并在存在 `probe_nonce` 时写入 `X-TM-Install-Probe` 请求头。
fn prepare_isolated_codex_probe_home(
    src_codex_dir: &Path,
    sandbox_root: &Path,
    probe_nonce: Option<&str>,
) -> Result<PathBuf, String> {
    let isolated_dir = sandbox_root.join("codex-home");
    fs::create_dir_all(&isolated_dir)
        .map_err(|e| format!("创建 Codex 验证隔离目录失败: {e}"))?;

    let src_cfg = src_codex_dir.join("config.toml");
    let raw_cfg = fs::read_to_string(&src_cfg)
        .map_err(|e| format!("读取 Codex 配置文件 {} 失败: {e}", src_cfg.display()))?;
    let mut doc: toml_edit::DocumentMut = raw_cfg
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("解析 Codex 配置文件失败: {e}"))?;

    // 隔离与网关模型连通性无关的用户侧插件/MCP/历史项，避免拖慢探针启动或误触发外部代理
    for noisy_key in [
        "mcp_servers",
        "plugins",
        "projects",
        "notify",
        "tui",
        "history",
        "analytics",
        "apps",
    ] {
        doc.remove(noisy_key);
    }

    let sanitized = match probe_nonce.map(str::trim).filter(|s| !s.is_empty()) {
        Some(nonce) => ccswitch::inject_codex_probe_header_toml(&doc.to_string(), nonce)?,
        None => doc.to_string(),
    };
    fs::write(isolated_dir.join("config.toml"), sanitized)
        .map_err(|e| format!("写入 Codex 隔离验证配置失败: {e}"))?;

    let src_catalog = src_codex_dir.join("token-matrix-model-catalog.json");
    if src_catalog.is_file() {
        fs::copy(
            &src_catalog,
            isolated_dir.join("token-matrix-model-catalog.json"),
        )
        .map_err(|e| format!("复制 Codex 模型目录用于验证失败: {e}"))?;
    }
    Ok(isolated_dir)
}

/// 为 Grok Build 探针构造隔离临时 HOME 目录：
/// 读取真实落盘的 `{src_grok_dir}/config.toml`，剔除 `[mcp_servers]` / `[plugins]`，
/// 确保目标探测模型存在并在存在 `probe_nonce` 时写入 `[model."<model>".extra_headers]."X-TM-Install-Probe"`。
fn prepare_isolated_grok_probe_home(
    src_grok_dir: &Path,
    sandbox_root: &Path,
    target_model: Option<&str>,
    probe_nonce: Option<&str>,
) -> Result<PathBuf, String> {
    let isolated_home = sandbox_root.join("grok-home");
    let dst_grok_dir = isolated_home.join(".grok");
    fs::create_dir_all(&dst_grok_dir)
        .map_err(|e| format!("创建 Grok Build 验证隔离目录失败: {e}"))?;

    let src_cfg = src_grok_dir.join("config.toml");
    let raw_cfg = fs::read_to_string(&src_cfg)
        .map_err(|e| format!("读取 Grok Build 配置文件 {} 失败: {e}", src_cfg.display()))?;
    let sanitized = ccswitch::inject_grok_probe_header_toml(&raw_cfg, target_model, probe_nonce)?;
    fs::write(dst_grok_dir.join("config.toml"), sanitized)
        .map_err(|e| format!("写入 Grok Build 隔离验证配置失败: {e}"))?;
    Ok(isolated_home)
}

fn friendly_probe_error_hint(id: ComponentId, raw_err: &str) -> Option<String> {
    if crate::models::is_subscription_quota_limited_text(raw_err) {
        return Some(crate::models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into());
    }
    if crate::models::is_quota_exhausted_text(raw_err) {
        return Some("当前模型钱包余额不足，请前往官网充值后继续".into());
    }
    let lower = raw_err.to_ascii_lowercase();
    let is_toolbox_schema_err = lower.contains("agent executor error")
        || lower.contains("advertises an invalid parameter schema")
        || (lower.contains("building toolbox:") && lower.contains("mcp_"));
    if is_toolbox_schema_err {
        if id == ComponentId::Agy {
            // Antigravity 探针已在零 mcp_config.json 的隔离目录运行，此时出现该报错可确定来自云端通道/上游而非本机配置
            return Some(
                "云端模型通道返回工具定义异常（非本机配置问题，请稍后重试或联系客服）".into(),
            );
        }
        return Some(
            "检测到本机第三方 MCP 工具定义异常（参数 Schema 非法），非 Token Matrix 服务故障；请检查或移除异常 MCP 配置"
                .into(),
        );
    }
    None
}

/// 判断探针失败是否为超时类的瞬时抖动（适合先执行一次确定性重试再决定是否触发 AI 自愈）。
/// 注意：若明确输出 `Authentication required`（例如旧版 `agy` 弹出 OAuth 等待 60s），不属于瞬态网络超时。
pub fn is_transient_probe_timeout(failure: &ProbeFailure) -> bool {
    let combined_lower = format!(
        "{}\n{}",
        failure.user_message.to_ascii_lowercase(),
        failure.diagnostic_detail.to_ascii_lowercase()
    );
    if combined_lower.contains("authentication required")
        || combined_lower.contains("authentication failed or timed out")
    {
        return false;
    }
    let detail_lower = failure.diagnostic_detail.to_ascii_lowercase();
    detail_lower.contains("timeout=")
        || failure.user_message.contains("验证超时")
        || detail_lower.contains("timed out")
}

/// 解析探针失败文本是否明确指向「当前复用的本机 CLI 版本过旧，不支持本次模型或必需参数」。
/// 返回 `Some(Some(required_ver))` 表示上游已给出精确最低版本号（例如 Anthropic 400 返回
/// `Claude Code 2.1.126 does not support this model; version 2.1.290 or newer is required`）；
/// 返回 `Some(None)` 表示确定性命中旧版 CLI 特征（如 `--tools` 未知参数、旧版 `agy` 仅认极少模型或卡 OAuth）。
/// 命中后调用方可在唤醒 AI 自愈前直接确定性升级至受管官方新版并复验，把 5 分钟 AI 排障降为 ~10 秒零 AI 升级。
pub fn detect_cli_version_too_old_probe_error(
    id: ComponentId,
    err_text: &str,
) -> Option<Option<String>> {
    let lower = err_text.to_ascii_lowercase();

    // 1. 通用上游模型版本拒绝："... does not support this model; version X.Y.Z or newer is required"
    if lower.contains("does not support this model")
        || lower.contains("or newer is required")
        || lower.contains("run 'claude update'")
    {
        if let Some(idx) = lower.find("version ") {
            let tail = &err_text[idx + "version ".len()..];
            if let Some(ver) = cli::extract_semver_from_version_output(tail) {
                return Some(Some(ver));
            }
        }
        return Some(None);
    }

    match id {
        ComponentId::Claude => {
            if lower.contains("unknown option '--tools'")
                || lower.contains("unknown option '--no-session-persistence'")
            {
                return Some(Some(cli::CLAUDE_PROBE_MIN_VERSION.to_owned()));
            }
        }
        ComponentId::Agy => {
            if (lower.contains("invalid model selection") && lower.contains("available models:"))
                || lower.contains("authentication required")
                || lower.contains("authentication failed or timed out")
            {
                return Some(None);
            }
        }
        ComponentId::Codex => {
            if (lower.contains("unknown field") || lower.contains("unrecognized"))
                && (lower.contains("model_catalog_url") || lower.contains("api_key_model_discovery"))
            {
                return Some(None);
            }
        }
        ComponentId::Grok => {
            if lower.contains("unexpected argument '--no-subagents'")
                || lower.contains("unexpected argument '--disable-web-search'")
                || lower.contains("unexpected argument '--output-format'")
            {
                return Some(None);
            }
        }
        _ => {}
    }

    None
}

/// 判断报错文本是否明确指向云端网关/上游渠道或账号额度异常（非本机配置/环境故障，禁止无意义触发本机 AI 自愈）。
pub fn is_upstream_non_local_error_text(msg: &str) -> bool {
    if crate::models::is_quota_or_subscription_limit_text(msg) {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    const UPSTREAM_MARKERS: &[&str] = &[
        "云端模型通道返回",
        "agent executor error",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
        "bad_gateway",
        "service_unavailable",
        "gateway_timeout",
        "too many requests",
        "rate_limit",
        "rate limit",
    ];
    UPSTREAM_MARKERS.iter().any(|m| lower.contains(m))
}

fn parse_agy_probe_json(stdout: &[u8]) -> Result<AgyProbeParsed, String> {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim();

    let parsed_doc: Option<Value> = serde_json::from_str::<Value>(trimmed)
        .ok()
        .filter(Value::is_object)
        .or_else(|| {
            trimmed.lines().rev().find_map(|line| {
                let candidate = line.trim();
                if !candidate.starts_with('{') || !candidate.ends_with('}') {
                    return None;
                }
                serde_json::from_str::<Value>(candidate)
                    .ok()
                    .filter(|v| {
                        v.is_object()
                            && (v.get("response").is_some()
                                || v.get("status").is_some()
                                || v.get("error").is_some())
                    })
            })
        });

    let doc = parsed_doc.ok_or_else(|| "解析 Antigravity JSON 响应失败".to_string())?;

    let non_empty_error = match doc.get("error") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(other) => Some(other.to_string()),
    };
    if let Some(err_text) = non_empty_error {
        let err_brief = Diagnostics::excerpt(&err_text, None, 220);
        return Err(format!("Antigravity 返回接口错误: {err_brief}"));
    }

    let status = doc
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let finished_reason = doc
        .get("finished_reason")
        .or_else(|| doc.get("finishedReason"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if let Some(st) = status.as_deref() {
        if st.eq_ignore_ascii_case("error") || st.eq_ignore_ascii_case("failed") {
            return Err(format!(
                "Antigravity 返回异常状态 status={st} finished_reason={}",
                finished_reason.as_deref().unwrap_or("none")
            ));
        }
    }

    let response = doc
        .get("response")
        .and_then(Value::as_str)
        .ok_or_else(|| "Antigravity 响应缺少文本内容".to_string())?
        .to_owned();

    Ok(AgyProbeParsed {
        response,
        status,
        finished_reason,
    })
}

/// 校验 Orca 桌面工作台启动后的三端 CLI 可发现性、持久化配置清洁度及宿主环境变量干扰。
/// `resolved_bins` 允许传入安装期已核验复用的合法外部原生二进制（如 macOS Homebrew），避免与零流量复用策略冲突；
/// 返回 `Ok(warnings)` 表示硬性条件全部就绪（附带非致命宿主环境变量警告）；返回 `Err` 表示存在需要修复的配置或 PATH 冲突。
pub fn verify_orca_cli_readiness(
    bin_dir: &Path,
    home_dir: &Path,
    authorized_clis: &[ComponentId],
    resolved_bins: &[(ComponentId, PathBuf)],
    expected_codex_models: &[String],
    expected_claude_tiers: &ccswitch::ClaudeTierModels,
    codex_remote_catalog_url: Option<&str>,
    claude_gateway_discovery_enabled: bool,
) -> Result<Vec<String>, String> {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 1. 校验 Orca 启动 PATH 能否将每个已授权 CLI 首位解析到其官方标准目录或已核验复用的原生二进制
    let local_app = dirs::data_local_dir();
    let mut official_dirs = preflight::official_cli_path_dirs(home_dir, local_app.as_deref());
    if !official_dirs.iter().any(|d| d == bin_dir) {
        official_dirs.push(bin_dir.to_path_buf());
    }
    let launch_path = setup_env::build_desktop_launch_path(&official_dirs[0], &official_dirs[1..])?;
    let search_dirs: Vec<PathBuf> = std::env::split_paths(&launch_path).collect();
    let norm_path = |p: &Path| -> String {
        let s = p.to_string_lossy().trim().to_owned();
        if cfg!(windows) {
            s.trim_end_matches(['\\', '/']).to_ascii_lowercase()
        } else {
            s.trim_end_matches('/').to_owned()
        }
    };

    for &id in authorized_clis {
        if !id.is_cli() {
            continue;
        }
        let expected_name = cli::binary_filename(id);
        let official_bin = cli::official_cli_binary_path(id, home_dir, local_app.as_deref());
        let explicit_bin = resolved_bins
            .iter()
            .find(|(cid, _)| *cid == id)
            .map(|(_, p)| p.as_path())
            .filter(|p| p.is_file());
        let expected_bin = if let Some(bin) = explicit_bin {
            bin.to_path_buf()
        } else if official_bin.is_file() {
            official_bin
        } else {
            bin_dir.join(expected_name)
        };
        if !expected_bin.is_file() {
            errors.push(format!(
                "{} 标准程序缺失: {}",
                id.title(),
                expected_bin.display()
            ));
            continue;
        }
        let expected_dir_key = expected_bin
            .parent()
            .map(norm_path)
            .unwrap_or_else(|| norm_path(bin_dir));
        let canon_expected =
            fs::canonicalize(&expected_bin).unwrap_or_else(|_| expected_bin.clone());
        let first_resolved = search_dirs.iter().find_map(|dir| {
            let cand = dir.join(expected_name);
            if cand.is_file() {
                Some((norm_path(dir), cand))
            } else {
                None
            }
        });
        match first_resolved {
            Some((dir_key, cand))
                if dir_key == expected_dir_key
                    || fs::canonicalize(&cand)
                        .map(|c| c == canon_expected)
                        .unwrap_or(false) => {}
            Some((_, other)) => {
                errors.push(format!(
                    "Orca 启动 PATH 优先解析到了外部 {} ({})，而非标准路径 {}",
                    id.title(),
                    other.display(),
                    expected_bin.display()
                ));
            }
            None => {
                errors.push(format!(
                    "Orca 启动 PATH 中未解析到 {} 可执行文件",
                    id.title()
                ));
            }
        }
    }

    // 2. 校验各已授权 CLI 的持久化配置文件清洁度与网关路由
    let cfg_dirs = ccswitch::resolve_ccswitch_config_dir_overrides(home_dir);
    let gw_root_lower = effective_gateway_root().to_ascii_lowercase();
    let gw_v1_lower = effective_gateway_openai_v1().to_ascii_lowercase();

    for &id in authorized_clis {
        match id {
            ComponentId::Claude => {
                let path = cfg_dirs.claude_dir.join("settings.json");
                match fs::read_to_string(&path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                {
                    None => errors.push(format!(
                        "Claude Code 配置文件缺失或 JSON 无效: {}",
                        path.display()
                    )),
                    Some(doc) => {
                        for bad_top in [
                            "apiKeyHelper",
                            "apiBaseUrl",
                            "apiKey",
                            "primaryModel",
                            "smallFastModel",
                            "model",
                            "fallbackModel",
                            "modelOverrides",
                            "modelPicker",
                        ] {
                            if doc.get(bad_top).is_some() {
                                errors.push(format!(
                                    "Claude Code settings.json 残留冲突顶层键 `{bad_top}`"
                                ));
                            }
                        }
                        let Some(env_map) = doc.get("env").and_then(Value::as_object) else {
                            errors.push("Claude Code settings.json 缺少 env 对象".into());
                            continue;
                        };
                        let base_ok = env_map
                            .get("ANTHROPIC_BASE_URL")
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.to_ascii_lowercase().starts_with(&gw_root_lower));
                        if !base_ok {
                            errors.push("Claude Code ANTHROPIC_BASE_URL 未指向 Token Matrix 网关".into());
                        }
                        let token_str = env_map
                            .get("ANTHROPIC_AUTH_TOKEN")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if token_str.trim().is_empty()
                            || token_str.to_ascii_uppercase().contains(ccswitch::PROXY_PLACEHOLDER)
                        {
                            errors.push("Claude Code ANTHROPIC_AUTH_TOKEN 缺失或残留代理占位符".into());
                        }
                        for forbidden in [
                            "ANTHROPIC_MODEL",
                            "ANTHROPIC_API_KEY",
                            "ANTHROPIC_SMALL_FAST_MODEL",
                        ] {
                            if env_map.contains_key(forbidden) {
                                errors.push(format!(
                                    "Claude Code settings.json env 存在禁止冲突键 `{forbidden}`"
                                ));
                            }
                        }
                        if claude_gateway_discovery_enabled
                            && env_map
                                .get("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY")
                                .and_then(Value::as_str)
                                != Some("1")
                        {
                            errors.push(
                                "Claude Code settings.json 缺少 CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY = \"1\""
                                    .into(),
                            );
                        }
                        // 检查优先级高于 settings.json 的 ~/.claude/settings.local.json 是否残留冲突供应商/模型键
                        let local_path = cfg_dirs.claude_dir.join("settings.local.json");
                        if let Ok(local_raw) = fs::read_to_string(&local_path) {
                            if let Ok(local_doc) = serde_json::from_str::<Value>(
                                local_raw.trim_start_matches('\u{feff}'),
                            ) {
                                for bad_top in [
                                    "apiKeyHelper",
                                    "apiBaseUrl",
                                    "apiKey",
                                    "primaryModel",
                                    "smallFastModel",
                                    "model",
                                    "fallbackModel",
                                    "modelOverrides",
                                    "modelPicker",
                                ] {
                                    if local_doc.get(bad_top).is_some() {
                                        errors.push(format!(
                                            "Claude Code settings.local.json 残留冲突顶层键 `{bad_top}`（会覆盖 settings.json）"
                                        ));
                                    }
                                }
                                if let Some(local_env) =
                                    local_doc.get("env").and_then(Value::as_object)
                                {
                                    for forbidden in [
                                        "ANTHROPIC_MODEL",
                                        "ANTHROPIC_API_KEY",
                                        "ANTHROPIC_SMALL_FAST_MODEL",
                                        "ANTHROPIC_AUTH_TOKEN",
                                    ] {
                                        if local_env.contains_key(forbidden) {
                                            errors.push(format!(
                                                "Claude Code settings.local.json env 存在冲突键 `{forbidden}`（会覆盖 settings.json）"
                                            ));
                                        }
                                    }
                                    if let Some(u) = local_env
                                        .get("ANTHROPIC_BASE_URL")
                                        .and_then(Value::as_str)
                                    {
                                        if !u.to_ascii_lowercase().starts_with(&gw_root_lower) {
                                            errors.push(
                                                "Claude Code settings.local.json 存在非 Token Matrix 的 ANTHROPIC_BASE_URL（会覆盖 settings.json）"
                                                    .into(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        for (env_key, expected_opt) in [
                            ("ANTHROPIC_DEFAULT_OPUS_MODEL", &expected_claude_tiers.opus),
                            ("ANTHROPIC_DEFAULT_SONNET_MODEL", &expected_claude_tiers.sonnet),
                            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", &expected_claude_tiers.haiku),
                            ("ANTHROPIC_DEFAULT_FABLE_MODEL", &expected_claude_tiers.fable),
                        ] {
                            if let Some(expected) = expected_opt.as_deref() {
                                let actual = env_map.get(env_key).and_then(Value::as_str);
                                if actual != Some(expected) {
                                    errors.push(format!(
                                        "Claude Code {env_key} 与规划不符 (期望 {expected}，实际 {:?})",
                                        actual
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            ComponentId::Codex => {
                let cfg_path = cfg_dirs.codex_dir.join("config.toml");
                let catalog_path = cfg_dirs.codex_dir.join("token-matrix-model-catalog.json");

                match fs::read_to_string(&cfg_path)
                    .ok()
                    .and_then(|raw| raw.parse::<DocumentMut>().ok())
                {
                    None => errors.push(format!(
                        "Codex CLI config.toml 缺失或 TOML 无效: {}",
                        cfg_path.display()
                    )),
                    Some(doc) => {
                        let provider_id = doc.get("model_provider").and_then(|i| i.as_str()).unwrap_or_default();
                        if !matches!(provider_id, "OpenAI" | "TokenMatrixSetup") {
                            errors.push("Codex config.toml 未选择受管供应商".into());
                        }
                        if doc.get("requires_openai_auth").and_then(|v| v.as_bool()) == Some(true) {
                            errors.push("Codex config.toml 顶层残留冲突的 requires_openai_auth = true".into());
                        }
                        let provider_tbl = doc
                            .get("model_providers")
                            .and_then(|mp| mp.get(provider_id));
                        let base_url = provider_tbl
                            .and_then(|tm| tm.get("base_url"))
                            .and_then(|b| b.as_str())
                            .unwrap_or("");
                        if ccswitch::contains_ccswitch_local_proxy_url(base_url) {
                            errors.push("Codex config.toml [model_providers.OpenAI].base_url 仍指向失效本地代理 127.0.0.1:15721".into());
                        } else if !base_url.trim_end_matches('/').eq_ignore_ascii_case(gw_v1_lower.trim_end_matches('/')) {
                            errors.push("Codex config.toml [model_providers.OpenAI].base_url 未指向 Token Matrix 网关".into());
                        }
                        if provider_tbl
                            .and_then(|tm| tm.get("requires_openai_auth"))
                            .and_then(|v| v.as_bool())
                            != Some(false)
                        {
                            errors.push("Codex config.toml [model_providers.OpenAI].requires_openai_auth 未设置为 false".into());
                        }
                        let bearer = provider_tbl
                            .and_then(|tm| tm.get("experimental_bearer_token"))
                            .and_then(|b| b.as_str())
                            .unwrap_or("");
                        if bearer.trim().is_empty()
                            || bearer.to_ascii_uppercase().contains(ccswitch::PROXY_PLACEHOLDER)
                        {
                            errors.push("Codex config.toml experimental_bearer_token 缺失或残留代理占位符".into());
                        }
                        let has_actor_auth_header = provider_tbl
                            .and_then(|tm| tm.get("http_headers"))
                            .and_then(|h| h.as_table_like())
                            .is_some_and(|tbl| {
                                tbl.iter().any(|(k, v)| {
                                    k.eq_ignore_ascii_case("x-openai-actor-authorization")
                                        && v.as_str().is_some_and(|s| !s.trim().is_empty())
                                })
                            });
                        if !has_actor_auth_header {
                            errors.push(
                                "Codex config.toml [model_providers.OpenAI].http_headers 缺少非空 x-openai-actor-authorization 请求头（内置生图必需）"
                                    .into(),
                            );
                        }
                        let image_gen_on = doc
                            .get("features")
                            .and_then(|f| f.as_table_like())
                            .and_then(|f| f.get("image_generation"))
                            .and_then(|v| v.as_bool())
                            == Some(true);
                        if !image_gen_on {
                            errors.push(
                                "Codex config.toml 缺少 [features].image_generation = true（内置生图必需）"
                                    .into(),
                            );
                        }
                        let expected_remote = codex_remote_catalog_url
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(remote_url) = expected_remote {
                            if doc.get("model_catalog_json").is_some() {
                                errors.push(
                                    "Codex config.toml 仍残留静态 model_catalog_json（会屏蔽在线模型目录发现）"
                                        .into(),
                                );
                            }
                            let actual_catalog_url = provider_tbl
                                .and_then(|tm| tm.get("model_catalog_url"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if actual_catalog_url != remote_url {
                                errors.push(format!(
                                    "Codex config.toml [model_providers.OpenAI].model_catalog_url 未指向官网目录 (期望 {remote_url}，实际 {actual_catalog_url})"
                                ));
                            }
                            let discovery_on = doc
                                .get("features")
                                .and_then(|f| f.get("api_key_model_discovery"))
                                .and_then(|v| v.as_bool())
                                == Some(true);
                            if !discovery_on {
                                errors.push(
                                    "Codex config.toml 缺少 [features].api_key_model_discovery = true"
                                        .into(),
                                );
                            }
                        } else if doc.get("model_catalog_json").and_then(|i| i.as_str()).is_none() {
                            errors.push("Codex config.toml 缺少 model_catalog_json 配置".into());
                        }
                        if ccswitch::has_unrecognized_codex_computer_use_keys(&doc) {
                            errors.push(
                                "Codex config.toml 残留未识别的桌面端 computer_use 配置项（如 always_allowed_app_ids）"
                                    .into(),
                            );
                        }
                        // 无条件校验：只要 config.toml 声明了 model_catalog_json，无论何种模式，对应磁盘文件必须存在且含非空 models 数组，
                        // 否则 codex app-server 启动即 ENOENT（Orca 报 "Codex couldn't start"）。
                        if let Some(cat_ref) = doc
                            .get("model_catalog_json")
                            .and_then(|i| i.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let ref_path = Path::new(cat_ref);
                            let resolved_cat = if ref_path.is_absolute() {
                                ref_path.to_path_buf()
                            } else {
                                cfg_dirs.codex_dir.join(ref_path)
                            };
                            let valid_cat = fs::read_to_string(&resolved_cat)
                                .ok()
                                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                                .and_then(|v| {
                                    v.get("models")
                                        .and_then(Value::as_array)
                                        .map(|arr| !arr.is_empty())
                                })
                                .unwrap_or(false);
                            if !valid_cat {
                                errors.push(format!(
                                    "Codex config.toml 引用的 model_catalog_json 文件缺失或 JSON 无效: {}",
                                    resolved_cat.display()
                                ));
                            }
                        }
                    }
                }

                let uses_remote_catalog = codex_remote_catalog_url
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if !uses_remote_catalog && !expected_codex_models.is_empty() {
                    match fs::read_to_string(&catalog_path)
                        .ok()
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    {
                        None => errors.push(format!(
                            "Codex 模型目录文件缺失或 JSON 无效: {}",
                            catalog_path.display()
                        )),
                        Some(cat) => {
                            let slugs: Vec<&str> = cat
                                .get("models")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|m| m.get("slug").and_then(Value::as_str))
                                        .collect()
                                })
                                .unwrap_or_default();
                            for exp in expected_codex_models {
                                if !slugs.iter().any(|s| s.eq_ignore_ascii_case(exp)) {
                                    errors.push(format!(
                                        "Codex 模型目录缺少主模型 `{exp}`"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            ComponentId::Agy => {
                let cfg_path = cfg_dirs.agy_config_dir.join("config.json");
                match fs::read_to_string(&cfg_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).ok())
                {
                    None => errors.push(format!(
                        "Antigravity CLI config.json 缺失或 JSON 无效: {}",
                        cfg_path.display()
                    )),
                    Some(doc) => {
                        let gw = doc.get("gateway");
                        let enabled = gw.and_then(|g| g.get("enabled")).and_then(Value::as_bool) == Some(true);
                        let url_ok = gw
                            .and_then(|g| g.get("url"))
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.to_ascii_lowercase().starts_with(&gw_root_lower));
                        let key_str = gw
                            .and_then(|g| g.get("apiKey"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !enabled || !url_ok {
                            errors.push("Antigravity config.json gateway 未启用或未指向 Token Matrix".into());
                        }
                        if key_str.trim().is_empty()
                            || key_str.to_ascii_uppercase().contains(ccswitch::PROXY_PLACEHOLDER)
                        {
                            errors.push("Antigravity config.json gateway.apiKey 缺失或残留代理占位符".into());
                        }
                    }
                }
                let agy_cli_settings = home_dir
                    .join(".gemini")
                    .join("antigravity-cli")
                    .join("settings.json");
                if let Ok(raw) = fs::read_to_string(&agy_cli_settings) {
                    if let Ok(sdoc) =
                        serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                    {
                        if sdoc.as_object().is_some_and(|m| m.contains_key("modelProvider")) {
                            errors.push(
                                "Antigravity settings.json 存在冲突键 `modelProvider`（会覆盖 gateway 鉴权）"
                                    .into(),
                            );
                        }
                    }
                }
            }
            ComponentId::Grok => {
                let cfg_path = cfg_dirs.grok_dir.join("config.toml");
                match fs::read_to_string(&cfg_path)
                    .ok()
                    .and_then(|raw| raw.parse::<DocumentMut>().ok())
                {
                    None => errors.push(format!(
                        "Grok Build config.toml 缺失或 TOML 无效: {}",
                        cfg_path.display()
                    )),
                    Some(doc) => {
                        let default_name = doc
                            .get("models")
                            .and_then(|m| m.as_table_like())
                            .and_then(|m| m.get("default"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let Some(model_name) = default_name else {
                            errors.push("Grok Build config.toml 缺少 [models].default 配置".into());
                            continue;
                        };
                        let Some(entry) = doc
                            .get("model")
                            .and_then(|m| m.as_table_like())
                            .and_then(|m| m.get(model_name))
                            .and_then(|v| v.as_table_like())
                        else {
                            errors.push(format!(
                                "Grok Build config.toml 缺少默认模型定义表 [model.\"{model_name}\"]"
                            ));
                            continue;
                        };
                        let base_url = entry
                            .get("base_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if ccswitch::contains_ccswitch_local_proxy_url(base_url) {
                            errors.push("Grok Build config.toml base_url 仍指向失效本地代理 127.0.0.1:15721".into());
                        } else if !base_url.to_ascii_lowercase().starts_with(&gw_v1_lower) {
                            errors.push("Grok Build config.toml base_url 未指向 Token Matrix 网关".into());
                        }
                        let api_key_str = entry
                            .get("api_key")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if api_key_str.trim().is_empty()
                            || api_key_str
                                .to_ascii_uppercase()
                                .contains(ccswitch::PROXY_PLACEHOLDER)
                        {
                            errors.push("Grok Build config.toml api_key 缺失或残留代理占位符".into());
                        }
                        let backend = entry
                            .get("api_backend")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if !backend.eq_ignore_ascii_case("responses") {
                            errors.push("Grok Build config.toml api_backend 未设置为 responses".into());
                        }
                        let ctx_ok = entry
                            .get("context_window")
                            .and_then(|v| v.as_integer())
                            .is_some_and(|n| n > 0);
                        if !ctx_ok {
                            errors.push("Grok Build config.toml 缺少正整数 context_window".into());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 3. 检测宿主操作系统环境变量及持久化 Shell/注册表配置是否存在可能遮蔽落盘配置的旧供应商变量（仅采集变量名，绝不读取/记录值）
    let is_shadowing_env_key = |raw_key: &str| -> bool {
        let upper = raw_key.trim().to_ascii_uppercase();
        if upper.starts_with("ANTHROPIC_CUSTOM_MODEL_OPTION") {
            return false;
        }
        upper.starts_with("ANTHROPIC_")
            || upper.starts_with("AGY_LLM_GATEWAY_")
            || matches!(
                upper.as_str(),
                "OPENAI_API_KEY"
                    | "OPENAI_BASE_URL"
                    | "CODEX_API_KEY"
                    | "CODEX_HOME"
                    | "CLAUDE_CONFIG_DIR"
                    | "GEMINI_API_KEY"
                    | "GOOGLE_API_KEY"
                    | "XAI_API_KEY"
                    | "XAI_BASE_URL"
                    | "GROK_API_KEY"
            )
    };
    let mut shadowing_env_keys: std::collections::BTreeSet<String> = std::env::vars()
        .filter_map(|(k, v)| {
            if !v.trim().is_empty() && is_shadowing_env_key(&k) {
                Some(k)
            } else {
                None
            }
        })
        .collect();
    #[cfg(not(windows))]
    {
        for rel in [".zprofile", ".zshrc", ".bash_profile", ".bashrc"] {
            if let Ok(raw) = fs::read_to_string(home_dir.join(rel)) {
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let rest = trimmed
                        .strip_prefix("export ")
                        .map(str::trim_start)
                        .unwrap_or(trimmed);
                    if let Some((lhs, rhs)) = rest.split_once('=') {
                        let key = lhs.trim();
                        if !rhs.trim().is_empty()
                            && !key.is_empty()
                            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                            && is_shadowing_env_key(key)
                        {
                            shadowing_env_keys.insert(format!("{key}({rel})"));
                        }
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
        for (hkey, subkey, scope) in [
            (HKEY_CURRENT_USER, "Environment", "HKCU"),
            (
                HKEY_LOCAL_MACHINE,
                r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                "HKLM",
            ),
        ] {
            if let Ok(reg) = RegKey::predef(hkey).open_subkey_with_flags(subkey, KEY_READ) {
                for (name, _) in reg.enum_values().flatten() {
                    if is_shadowing_env_key(&name) {
                        shadowing_env_keys.insert(format!("{name}({scope})"));
                    }
                }
            }
        }
    }
    if !shadowing_env_keys.is_empty() {
        let joined: Vec<String> = shadowing_env_keys.into_iter().collect();
        warnings.push(format!(
            "检测到系统/Shell 环境变量存在可能影响终端直连的变量（{}），若终端或 Orca 仍走老额度请清理对应旧第三方变量",
            joined.join(", ")
        ));
    }

    if errors.is_empty() {
        Ok(warnings)
    } else {
        Err(errors.join("；"))
    }
}

/// 使用客户端自身的持久化配置发起真实模型口令挑战，并返回可供诊断上报的完整脱敏元数据。
pub async fn probe_agent_connection(
    id: ComponentId,
    binary: &Path,
    api_key: Option<&str>,
    model_hint: Option<&str>,
    home_dir: &Path,
    probe_nonce: Option<&str>,
) -> Result<ProbeOutcome, ProbeFailure> {
    let started = Instant::now();
    let env_ctx = format_probe_env_context(id, binary, model_hint, home_dir, api_key);
    let make_fail = |user_message: String, exit_code: Option<i32>, extra: String| ProbeFailure {
        user_message,
        diagnostic_detail: format!("{env_ctx} | {extra}"),
        exit_code,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };

    let dir = tempfile::Builder::new()
        .prefix("tm-probe-")
        .tempdir()
        .map_err(|e| {
            make_fail(
                format!("创建验证临时目录失败: {e}"),
                None,
                format!("tempdir_err={e}"),
            )
        })?;
    let clean_nonce = probe_nonce.map(str::trim).filter(|s| !s.is_empty());
    let challenge = match clean_nonce {
        Some(nonce) => format!("OK-{nonce}"),
        None => format!("OK-{}", dir.path().file_name().unwrap().to_string_lossy()),
    };
    let prompt = format!("Reply with only {challenge}");

    let cfg_dirs = ccswitch::resolve_ccswitch_config_dir_overrides(home_dir);
    let explicit_model = model_hint.map(str::trim).filter(|m| !m.is_empty());
    let mut cmd = Command::new(binary);
    let outer_timeout = match id {
        ComponentId::Codex => {
            // 剥离宿主环境可能残留的旧 OpenAI 变量，并通过隔离 CODEX_HOME 避免用户既有 MCP/插件/OAuth 拖慢探针
            for var in [
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "OPENAI_ORG_ID",
                "OPENAI_PROJECT",
                "CODEX_API_KEY",
            ] {
                cmd.env_remove(var);
            }
            let isolated_codex_home =
                prepare_isolated_codex_probe_home(&cfg_dirs.codex_dir, dir.path(), clean_nonce)
                    .map_err(|e| make_fail(e.clone(), None, format!("codex_isolate_err={e}")))?;
            cmd.env("CODEX_HOME", &isolated_codex_home);
            cmd.args([
                "exec",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "-c",
                "cli_auth_credentials_store=\"file\"",
                "--output-last-message",
                "reply.txt",
            ]);
            if let Some(model) = explicit_model {
                cmd.args(["--model", model]);
            }
            cmd.arg(&prompt);
            Duration::from_secs(90)
        }
        ComponentId::Claude => {
            // 彻底剥离宿主环境所有 ANTHROPIC_*（含 ANTHROPIC_DEFAULT_FABLE_MODEL / ANTHROPIC_CUSTOM_HEADERS / *_NAME / *_DESCRIPTION）
            // 与 CLAUDE_CODE_* 变量，确保探针严格校验刚写入的 settings.json
            for (k, _) in std::env::vars() {
                let upper = k.to_ascii_uppercase();
                if upper.starts_with("ANTHROPIC_") || upper.starts_with("CLAUDE_CODE_") {
                    cmd.env_remove(&k);
                }
            }
            let default_host_claude_dir = dirs::home_dir()
                .map(|h| h.join(".claude"))
                .unwrap_or_else(|| home_dir.join(".claude"));
            if cfg_dirs.claude_dir != default_host_claude_dir {
                cmd.env("CLAUDE_CONFIG_DIR", &cfg_dirs.claude_dir);
            }
            if let Some(nonce) = clean_nonce {
                cmd.env(
                    "ANTHROPIC_CUSTOM_HEADERS",
                    format!("X-TM-Install-Probe: {nonce}"),
                );
            }
            // 禁止探针期拉起 Claude Code 后台自动更新器（否则会在 ~/.local/bin 写入 .new 临时文件并与安装器/快照竞争）
            cmd.env("DISABLE_AUTOUPDATER", "1")
                .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
            cmd.args([
                "-p",
                &prompt,
                "--output-format",
                "text",
                "--tools",
                "",
                "--no-session-persistence",
                "--strict-mcp-config",
            ]);
            if let Some(model) = explicit_model {
                cmd.args(["--model", model]);
            }
            Duration::from_secs(65)
        }
        ComponentId::Agy => {
            // 整族剥离宿主环境所有 AGY_LLM_GATEWAY_* / GEMINI_API_KEY / GOOGLE_API_KEY / GOOGLE_CLOUD_*，
            // 防止残留 AGY_LLM_GATEWAY_MODELS / EXTRA_MODELS / PROXY_URL 干扰隔离探针。
            for (k, _) in std::env::vars() {
                let upper = k.to_ascii_uppercase();
                if upper.starts_with("AGY_LLM_GATEWAY_")
                    || upper.starts_with("GOOGLE_CLOUD_")
                    || matches!(upper.as_str(), "GEMINI_API_KEY" | "GOOGLE_API_KEY")
                {
                    cmd.env_remove(&k);
                }
            }
            let isolated_home = prepare_isolated_agy_probe_home(home_dir, dir.path()).map_err(|e| {
                make_fail(e.clone(), None, format!("agy_isolate_err={e}"))
            })?;
            cmd.env("HOME", &isolated_home)
                .env("USERPROFILE", &isolated_home)
                .env("GEMINI_CLI_TRUST_WORKSPACE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            cmd.args([
                "-p",
                &prompt,
                "--output-format",
                "json",
                "--print-timeout",
                "60s",
            ]);
            // 显式指定规划模型，避免 agy 忽略 gateway.model 并自动落到未配置 checkpoint 的模型
            if let Some(model) = explicit_model {
                cmd.args(["--model", model]);
            }
            // 为 agy 自身的 60s --print-timeout 预留 15s 刷新 JSON 错误与 stderr 的缓冲时间
            Duration::from_secs(75)
        }
        ComponentId::Grok => {
            for var in [
                "XAI_API_KEY",
                "XAI_BASE_URL",
                "GROK_API_KEY",
                "GROK_BASE_URL",
                "GROK_MODEL",
            ] {
                cmd.env_remove(var);
            }
            let isolated_home = prepare_isolated_grok_probe_home(
                &cfg_dirs.grok_dir,
                dir.path(),
                explicit_model,
                clean_nonce,
            )
            .map_err(|e| make_fail(e.clone(), None, format!("grok_isolate_err={e}")))?;
            cmd.env("HOME", &isolated_home)
                .env("USERPROFILE", &isolated_home)
                .env("GROK_STORAGE_MODE", "local");
            cmd.args([
                "-p",
                &prompt,
                "--output-format",
                "plain",
                "--tools",
                "",
                "--no-memory",
                "--no-plan",
                "--no-subagents",
                "--disable-web-search",
                "--max-turns",
                "1",
            ]);
            if let Some(model) = explicit_model {
                cmd.args(["--model", model]);
            }
            Duration::from_secs(75)
        }
        _ => {
            return Err(make_fail(
                "桌面组件无需模型探针".into(),
                None,
                "unsupported_component".into(),
            ));
        }
    };

    cmd.current_dir(dir.path())
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let out = tokio::time::timeout(outer_timeout, cmd.output())
        .await
        .map_err(|_| {
            make_fail(
                format!("{} 模型连接验证超时", id.title()),
                None,
                format!("timeout={}s", outer_timeout.as_secs()),
            )
        })?
        .map_err(|e| {
            make_fail(
                format!("启动 {} 验证进程失败: {e}", id.title()),
                None,
                format!("spawn_err={e}"),
            )
        })?;

    let exit_code = out.status.code();
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let stderr_str = String::from_utf8_lossy(&out.stderr);
    let io_diag = format!(
        "exit={:?} stdoutB={} stderrB={} stdout={} stderr={}",
        exit_code,
        out.stdout.len(),
        out.stderr.len(),
        Diagnostics::excerpt(stdout_str.trim(), api_key, 1000),
        Diagnostics::excerpt(stderr_str.trim(), api_key, 1000),
    );

    if !out.status.success() {
        let raw_err = if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            stdout_str.trim()
        };
        let user_msg = friendly_probe_error_hint(id, raw_err).unwrap_or_else(|| {
            let brief = Diagnostics::excerpt(raw_err, api_key, 220);
            format!(
                "{} 连接验证进程返回非零状态 ({:?}): {}",
                id.title(),
                exit_code,
                brief
            )
        });
        return Err(make_fail(user_msg, exit_code, io_diag));
    }

    let (reply, meta_note) = match id {
        ComponentId::Codex => {
            let text = fs::read_to_string(dir.path().join("reply.txt")).map_err(|e| {
                make_fail(
                    "未读取到 Codex 验证回执".into(),
                    exit_code,
                    format!("reply_file_err={e} | {io_diag}"),
                )
            })?;
            (text, String::new())
        }
        ComponentId::Agy => {
            let parsed = parse_agy_probe_json(&out.stdout)
                .map_err(|msg| make_fail(msg, exit_code, io_diag.clone()))?;
            let note = format!(
                "agy_status={} finished_reason={}",
                parsed.status.as_deref().unwrap_or("none"),
                parsed.finished_reason.as_deref().unwrap_or("none"),
            );
            (parsed.response, note)
        }
        _ => (stdout_str.into_owned(), String::new()),
    };

    if reply.trim().contains(&challenge) {
        Ok(ProbeOutcome {
            elapsed_ms: started.elapsed().as_millis() as u64,
            stdout_bytes: out.stdout.len(),
            stderr_bytes: out.stderr.len(),
        })
    } else {
        let reply_excerpt = Diagnostics::excerpt(reply.trim(), api_key, 400);
        let user_msg = friendly_probe_error_hint(id, reply.trim())
            .unwrap_or_else(|| format!("{} 模型口令回执不匹配", id.title()));
        Err(make_fail(
            user_msg,
            exit_code,
            format!("expected={challenge} actual={reply_excerpt} {meta_note} | {io_diag}"),
        ))
    }
}

/// 判断本次连接检查失败是否属于「特定模型暂不可用 / 上游无可用账号」，适合自动切换至下一个候选模型复验。
/// 认证失败（401）、客户端策略拒绝（403）、额度耗尽或进程超时等全局错误直接返回 false，避免无效重试。
pub fn should_try_fallback_model(failure: &ProbeFailure) -> bool {
    let combined = format!(
        "{}\n{}",
        failure.user_message.to_ascii_lowercase(),
        failure.diagnostic_detail.to_ascii_lowercase()
    );

    if crate::models::is_quota_or_subscription_limit_text(&combined) {
        return false;
    }
    const HARD_STOP_MARKERS: &[&str] = &[
        "401",
        "unauthorized",
        "invalid api key",
        "authentication failed",
        "403",
        "permission_denied",
        "只能在",
        "请在",
        "额度",
        "验证超时",
        "timeout=",
        "advertises an invalid parameter schema",
        "building toolbox:",
        "第三方 mcp",
    ];
    if HARD_STOP_MARKERS.iter().any(|m| combined.contains(m)) {
        return false;
    }

    const MODEL_UNAVAILABLE_MARKERS: &[&str] = &[
        "503",
        "service unavailable",
        "no available",
        "model not found",
        "model_not_found",
        "unknown model",
        "not recognized as a known model",
        "invalid model",
        "not supported",
        "unsupported model",
        "404",
        "502",
        "504",
        "overloaded",
        "resource_exhausted",
        "429",
    ];
    MODEL_UNAVAILABLE_MARKERS
        .iter()
        .any(|m| combined.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_json_with_omitted_or_empty_error_and_leading_noise() {
        let ok_plain = br#"{"status":"SUCCESS","response":"OK-tm-probe-123\n"}"#;
        let parsed = parse_agy_probe_json(ok_plain).unwrap();
        assert_eq!(parsed.response, "OK-tm-probe-123\n");
        assert_eq!(parsed.status.as_deref(), Some("SUCCESS"));

        let ok_empty_error =
            br#"{"status":"SUCCESS","response":"OK-tm-probe-123","error":""}"#;
        let parsed_empty = parse_agy_probe_json(ok_empty_error).unwrap();
        assert_eq!(parsed_empty.response, "OK-tm-probe-123");

        let ok_with_leading_notice =
            b"Update available: 1.5.30\n{\"status\":\"SUCCESS\",\"response\":\"OK-tm-probe-999\"}\n";
        let parsed_noisy = parse_agy_probe_json(ok_with_leading_notice).unwrap();
        assert_eq!(parsed_noisy.response, "OK-tm-probe-999");

        let real_err =
            br#"{"status":"ERROR","response":"","error":"authentication failed or timed out"}"#;
        let err = parse_agy_probe_json(real_err).unwrap_err();
        assert!(err.contains("authentication failed"));

        let status_err = br#"{"status":"ERROR","response":""}"#;
        let err2 = parse_agy_probe_json(status_err).unwrap_err();
        assert!(err2.contains("ERROR"));
    }

    #[test]
    fn classifies_model_availability_failures_for_fallback() {
        let codex_503 = ProbeFailure {
            user_message: "Codex CLI 连接验证进程返回非零状态 (Some(1)): unexpected status 503 Service Unavailable".into(),
            diagnostic_detail: "model=gpt-6.3-astra | stderr=\"ERROR: unexpected status 503 Service Unavailable\"".into(),
            exit_code: Some(1),
            elapsed_ms: 53978,
        };
        assert!(should_try_fallback_model(&codex_503));

        let agy_m50 = ProbeFailure {
            user_message: "Antigravity CLI 连接验证进程返回非零状态 (Some(3)): unknown model key MODEL_PLACEHOLDER_M50: model not found".into(),
            diagnostic_detail: "model=gemini-4-carbon".into(),
            exit_code: Some(3),
            elapsed_ms: 1781,
        };
        assert!(should_try_fallback_model(&agy_m50));

        let auth_403 = ProbeFailure {
            user_message: "403 Gemini 模型只能在 Antigravity CLI 中使用".into(),
            diagnostic_detail: "status=PERMISSION_DENIED".into(),
            exit_code: Some(1),
            elapsed_ms: 500,
        };
        assert!(!should_try_fallback_model(&auth_403));

        let timeout_err = ProbeFailure {
            user_message: "Codex CLI 模型连接验证超时".into(),
            diagnostic_detail: "timeout=65s".into(),
            exit_code: None,
            elapsed_ms: 65000,
        };
        assert!(!should_try_fallback_model(&timeout_err));

        let mcp_schema_err = ProbeFailure {
            user_message: "检测到本机第三方 MCP 工具定义异常".into(),
            diagnostic_detail: "building toolbox: tool \"mcp_ctx_run_command\" advertises an invalid parameter schema".into(),
            exit_code: Some(1),
            elapsed_ms: 4200,
        };
        assert!(!should_try_fallback_model(&mcp_schema_err));
    }

    #[test]
    fn isolates_agy_probe_home_without_copying_user_mcp_config() {
        let home = tempfile::tempdir().unwrap();
        let probe_root = tempfile::tempdir().unwrap();
        let cfg_dir = home.path().join(".gemini").join("config");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("config.json"), r#"{"gateway":{"enabled":true}}"#).unwrap();
        fs::write(cfg_dir.join("mcp_config.json"), r#"{"mcpServers":{"broken":{}}}"#).unwrap();

        let isolated = prepare_isolated_agy_probe_home(home.path(), probe_root.path()).unwrap();
        assert!(isolated.join(".gemini/config/config.json").is_file());
        assert!(!isolated.join(".gemini/config/mcp_config.json").exists());

        let agy_hint = friendly_probe_error_hint(
            ComponentId::Agy,
            "⚠ agent executor error: building toolbox: tool \"mcp_ctx_run_command\" advertises an invalid parameter schema",
        );
        assert!(
            agy_hint.as_deref().is_some_and(|s| s.contains("云端模型通道")),
            "got: {agy_hint:?}"
        );

        let quota_hint = friendly_probe_error_hint(
            ComponentId::Codex,
            "ERROR: 模型钱包余额不足，请在官网充值后继续使用。",
        );
        assert!(
            quota_hint.as_deref().is_some_and(crate::models::is_quota_exhausted_text),
            "got: {quota_hint:?}"
        );
        assert!(is_upstream_non_local_error_text("模型钱包余额不足，请在官网充值后继续使用。"));
        assert!(!should_try_fallback_model(&ProbeFailure {
            user_message: "当前模型钱包余额不足，请前往官网充值后继续".into(),
            diagnostic_detail: "status=429 insufficient_quota".into(),
            exit_code: Some(1),
            elapsed_ms: 420,
        }));

        let sub_hint = friendly_probe_error_hint(
            ComponentId::Claude,
            r#"HTTP 429 {"error":{"code":"quota_reached","message":"5 小时内的额度已用完，2 小时后恢复。"}}"#,
        );
        assert_eq!(
            sub_hint.as_deref(),
            Some(crate::models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE)
        );
        assert!(is_upstream_non_local_error_text(sub_hint.as_deref().unwrap()));
        assert!(!should_try_fallback_model(&ProbeFailure {
            user_message: crate::models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into(),
            diagnostic_detail: "status=429 quota_reached".into(),
            exit_code: Some(1),
            elapsed_ms: 350,
        }));

        assert!(is_upstream_non_local_error_text(agy_hint.as_deref().unwrap()));

        let local_hint = friendly_probe_error_hint(
            ComponentId::Codex,
            "building toolbox: tool \"mcp_ctx_run_command\" advertises an invalid parameter schema",
        );
        assert!(local_hint.as_deref().is_some_and(|s| s.contains("第三方 MCP")));
    }

    #[test]
    fn isolated_codex_probe_home_strips_mcp_plugins_and_injects_probe_header() {
        let tmp = tempfile::tempdir().unwrap();
        let src_codex = tmp.path().join("src-codex");
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&src_codex).unwrap();
        fs::create_dir_all(&sandbox).unwrap();

        let raw = r#"
model_provider = "OpenAI"
model = "gpt-6.2-sol"
model_catalog_json = "token-matrix-model-catalog.json"
notify = ["bash", "-c", "echo hi"]

[model_providers.OpenAI]
name = "OpenAI"
base_url = "https://token-matrix.com/v1"
wire_api = "responses"
requires_openai_auth = false
experimental_bearer_token = "sk-tm-test"
supports_websockets = true
http_headers = { "x-codex-turn-metadata" = "1", "x-tm-install-probe" = "stale-nonce" }
env_http_headers = { "X-TM-Install-Probe" = "ENV_STALE_PROBE" }

[mcp_servers.broken]
command = "node"
args = ["missing.mjs"]

[plugins."heavy@marketplace"]
enabled = true
"#;
        fs::write(src_codex.join("config.toml"), raw).unwrap();
        fs::write(src_codex.join("auth.json"), r#"{"access_token":"old"}"#).unwrap();
        fs::write(
            src_codex.join("token-matrix-model-catalog.json"),
            r#"{"models":[]}"#,
        )
        .unwrap();

        let isolated =
            prepare_isolated_codex_probe_home(&src_codex, &sandbox, Some("tmprobe-abc12345"))
                .unwrap();
        let out_toml = fs::read_to_string(isolated.join("config.toml")).unwrap();
        assert!(!out_toml.contains("mcp_servers"), "must strip mcp_servers: {out_toml}");
        assert!(!out_toml.contains("plugins"), "must strip plugins: {out_toml}");
        assert!(!out_toml.contains("notify"), "must strip notify: {out_toml}");
        assert!(out_toml.contains("X-TM-Install-Probe"), "must inject probe header: {out_toml}");
        assert!(out_toml.contains("tmprobe-abc12345"), "must carry nonce: {out_toml}");
        assert!(!out_toml.contains("stale-nonce"), "must deduplicate case-insensitive probe header: {out_toml}");
        assert!(!out_toml.contains("ENV_STALE_PROBE"), "must strip conflicting env_http_headers probe entry: {out_toml}");
        assert!(out_toml.contains("supports_websockets = false"), "probe config must set supports_websockets = false defense-in-depth: {out_toml}");
        assert!(out_toml.contains("x-codex-turn-metadata"), "must preserve non-probe headers: {out_toml}");
        assert!(out_toml.contains("sk-tm-test"), "must preserve bearer token: {out_toml}");
        assert!(!isolated.join("auth.json").exists(), "must not copy user auth.json");
        assert!(isolated.join("token-matrix-model-catalog.json").is_file());

        // Live source config.toml must remain untouched
        let live_after = fs::read_to_string(src_codex.join("config.toml")).unwrap();
        assert!(live_after.contains("supports_websockets = true"));

        // Without probe_nonce (non-subsidized degraded check), native transport setting is preserved
        let sandbox_no_nonce = tmp.path().join("sandbox-no-nonce");
        let isolated_no_nonce =
            prepare_isolated_codex_probe_home(&src_codex, &sandbox_no_nonce, None).unwrap();
        let no_nonce_toml = fs::read_to_string(isolated_no_nonce.join("config.toml")).unwrap();
        assert!(no_nonce_toml.contains("supports_websockets = true"));
    }

    #[test]
    fn verifies_orca_cli_readiness_passes_on_clean_configs_and_catches_anthropic_model_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let home = tmp.path().join("home");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        for id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
            let bin = bin_dir.join(cli::binary_filename(id));
            fs::write(&bin, b"#!/bin/sh\necho ok\n").unwrap();
        }

        let tiers = ccswitch::ClaudeTierModels {
            opus: Some("claude-opus-5-5".into()),
            sonnet: Some("claude-sonnet-5-5".into()),
            haiku: Some("claude-haiku-5-5".into()),
            fable: None,
            ..Default::default()
        };
        let sel = ccswitch::AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec!["gpt-6.3-astra".into(), "gpt-6.2-sol".into()],
            codex_remote_catalog_url: None,
            claude_model: Some("claude-sonnet-5-5".into()),
            claude_tiers: tiers.clone(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: Some("gemini-4-carbon".into()),
            grok_model: None,
        };
        ccswitch::seed_silent_configuration(&home, "sk-tm-ready-check", &sel).unwrap();

        let ok = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Codex, ComponentId::Claude, ComponentId::Agy],
            &[],
            &["gpt-6.3-astra".into(), "gpt-6.2-sol".into()],
            &tiers,
            None,
            false,
        );
        assert!(ok.is_ok(), "expected readiness pass, got: {ok:?}");

        // 注入冲突的 ANTHROPIC_MODEL，应被确定性校验拦截
        let claude_path = home.join(".claude").join("settings.json");
        let mut doc: Value =
            serde_json::from_str(&fs::read_to_string(&claude_path).unwrap()).unwrap();
        doc["env"]["ANTHROPIC_MODEL"] = serde_json::json!("claude-sonnet-5-5");
        fs::write(&claude_path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

        let err = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Claude],
            &[],
            &[],
            &tiers,
            None,
            false,
        )
        .unwrap_err();
        assert!(err.contains("ANTHROPIC_MODEL"), "unexpected err: {err}");

        // 校验远程在线目录模式 + Claude 动态发现门控：通过；残留 model_catalog_json 或 settings.local.json 冲突均应拦截
        let remote_url = "https://www.token-matrix.com/api/catalog/codex";
        let remote_sel = ccswitch::AgentSelection {
            codex_remote_catalog_url: Some(remote_url.into()),
            claude_gateway_discovery_enabled: true,
            ..sel
        };
        ccswitch::seed_silent_configuration(&home, "sk-tm-ready-check", &remote_sel).unwrap();
        let remote_ok = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Codex, ComponentId::Claude, ComponentId::Agy],
            &[],
            &["gpt-6.3-astra".into(), "gpt-6.2-sol".into()],
            &tiers,
            Some(remote_url),
            true,
        );
        assert!(remote_ok.is_ok(), "expected remote catalog readiness pass, got: {remote_ok:?}");

        // settings.local.json 注入冲突键应被拦截
        fs::write(
            home.join(".claude").join("settings.local.json"),
            r#"{"env":{"ANTHROPIC_MODEL":"claude-old-override"}}"#,
        )
        .unwrap();
        let local_err = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Claude],
            &[],
            &[],
            &tiers,
            Some(remote_url),
            true,
        )
        .unwrap_err();
        assert!(
            local_err.contains("settings.local.json") && local_err.contains("ANTHROPIC_MODEL"),
            "unexpected local settings err: {local_err}"
        );
        let _ = fs::remove_file(home.join(".claude").join("settings.local.json"));

        let codex_cfg_path = home.join(".codex").join("config.toml");
        let mut cdoc: DocumentMut = fs::read_to_string(&codex_cfg_path)
            .unwrap()
            .parse()
            .unwrap();
        cdoc["model_catalog_json"] = toml_edit::value("token-matrix-model-catalog.json");
        fs::write(&codex_cfg_path, cdoc.to_string()).unwrap();
        let stale_err = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Codex],
            &[],
            &[],
            &tiers,
            Some(remote_url),
            true,
        )
        .unwrap_err();
        assert!(
            stale_err.contains("model_catalog_json"),
            "expected stale model_catalog_json error, got: {stale_err}"
        );

        // 静态模式且 expected_codex_models 为空时，若 config.toml 引用的 model_catalog_json 磁盘文件缺失，也必须拦截
        let static_err = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Codex],
            &[],
            &[],
            &tiers,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            static_err.contains("model_catalog_json") && static_err.contains("缺失"),
            "expected missing model_catalog_json file error, got: {static_err}"
        );

        // 顶层残留 requires_openai_auth = true 时必须拦截
        cdoc.remove("model_catalog_json");
        cdoc["requires_openai_auth"] = toml_edit::value(true);
        fs::write(&codex_cfg_path, cdoc.to_string()).unwrap();
        let top_auth_err = verify_orca_cli_readiness(
            &bin_dir,
            &home,
            &[ComponentId::Codex],
            &[],
            &[],
            &tiers,
            Some(remote_url),
            true,
        )
        .unwrap_err();
        assert!(
            top_auth_err.contains("requires_openai_auth"),
            "expected top-level requires_openai_auth error, got: {top_auth_err}"
        );
    }

    #[test]
    fn verifies_codex_imagegen_actor_header_and_feature_flag_strictly() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let home = tmp.path().join("home");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let codex_bin = bin_dir.join(cli::binary_filename(ComponentId::Codex));
        fs::write(&codex_bin, b"#!/bin/sh\necho ok\n").unwrap();

        let tiers = ccswitch::ClaudeTierModels::default();
        let sel = ccswitch::AgentSelection {
            codex_model: Some("gpt-6.3-astra".into()),
            codex_models: vec!["gpt-6.3-astra".into()],
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: tiers.clone(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: None,
        };
        ccswitch::seed_silent_configuration(&home, "sk-img-mock-test-key", &sel).unwrap();

        let check = || {
            verify_orca_cli_readiness(
                &bin_dir,
                &home,
                &[ComponentId::Codex],
                &[],
                &["gpt-6.3-astra".into()],
                &tiers,
                None,
                false,
            )
        };
        assert!(check().is_ok(), "fresh seeded config should pass: {:?}", check());

        let cfg_path = home.join(".codex").join("config.toml");
        let clean_raw = fs::read_to_string(&cfg_path).unwrap();

        // 1. 缺失整个 http_headers 表 -> 必须拦截
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        doc["model_providers"]["OpenAI"]
            .as_table_like_mut()
            .unwrap()
            .remove("http_headers");
        fs::write(&cfg_path, doc.to_string()).unwrap();
        let err_no_headers = check().unwrap_err();
        assert!(
            err_no_headers.contains("x-openai-actor-authorization"),
            "expected missing http_headers error, got: {err_no_headers}"
        );

        // 2. http_headers 存在但缺少 x-openai-actor-authorization -> 必须拦截
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        let mut other_headers = toml_edit::InlineTable::new();
        other_headers.insert("x-custom-header", toml_edit::Value::from("1"));
        doc["model_providers"]["OpenAI"]["http_headers"] = toml_edit::value(other_headers);
        fs::write(&cfg_path, doc.to_string()).unwrap();
        let err_missing_key = check().unwrap_err();
        assert!(
            err_missing_key.contains("x-openai-actor-authorization"),
            "expected missing actor header error, got: {err_missing_key}"
        );

        // 3. x-openai-actor-authorization 为空字符串或仅空白 -> 必须拦截
        for blank in ["", "   "] {
            let mut doc: DocumentMut = clean_raw.parse().unwrap();
            let mut empty_headers = toml_edit::InlineTable::new();
            empty_headers.insert("x-openai-actor-authorization", toml_edit::Value::from(blank));
            doc["model_providers"]["OpenAI"]["http_headers"] = toml_edit::value(empty_headers);
            fs::write(&cfg_path, doc.to_string()).unwrap();
            let err_blank = check().unwrap_err();
            assert!(
                err_blank.contains("x-openai-actor-authorization"),
                "expected blank actor header error for {blank:?}, got: {err_blank}"
            );
        }

        // 4. x-openai-actor-authorization 为非字符串类型 -> 必须拦截
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        let mut bad_type_headers = toml_edit::InlineTable::new();
        bad_type_headers.insert("x-openai-actor-authorization", toml_edit::Value::from(true));
        doc["model_providers"]["OpenAI"]["http_headers"] = toml_edit::value(bad_type_headers);
        fs::write(&cfg_path, doc.to_string()).unwrap();
        let err_non_str = check().unwrap_err();
        assert!(
            err_non_str.contains("x-openai-actor-authorization"),
            "expected non-string actor header error, got: {err_non_str}"
        );

        // 5. 大小写变体（内联表与标准子表两种写法）均应通过
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        let mut mixed_headers = toml_edit::InlineTable::new();
        mixed_headers.insert(
            "X-OpenAI-Actor-Authorization",
            toml_edit::Value::from("local-image-extension"),
        );
        doc["model_providers"]["OpenAI"]["http_headers"] = toml_edit::value(mixed_headers);
        fs::write(&cfg_path, doc.to_string()).unwrap();
        assert!(
            check().is_ok(),
            "mixed-case inline http_headers should pass: {:?}",
            check()
        );

        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        let mut sub_tbl = toml_edit::Table::new();
        sub_tbl["X-OPENAI-ACTOR-AUTHORIZATION"] = toml_edit::value("local-image-extension");
        doc["model_providers"]["OpenAI"]["http_headers"] = toml_edit::Item::Table(sub_tbl);
        fs::write(&cfg_path, doc.to_string()).unwrap();
        assert!(
            check().is_ok(),
            "uppercase subtable http_headers should pass: {:?}",
            check()
        );

        // 6. [features].image_generation = false -> 必须拦截
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        doc["features"]["image_generation"] = toml_edit::value(false);
        fs::write(&cfg_path, doc.to_string()).unwrap();
        let err_img_false = check().unwrap_err();
        assert!(
            err_img_false.contains("image_generation"),
            "expected image_generation=false error, got: {err_img_false}"
        );

        // 7. [features] 中缺失 image_generation -> 必须拦截
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        doc["features"]
            .as_table_like_mut()
            .unwrap()
            .remove("image_generation");
        fs::write(&cfg_path, doc.to_string()).unwrap();
        let err_img_missing = check().unwrap_err();
        assert!(
            err_img_missing.contains("image_generation"),
            "expected missing image_generation error, got: {err_img_missing}"
        );

        // 8. 整个 [features] 表缺失 -> 必须拦截
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        doc.remove("features");
        fs::write(&cfg_path, doc.to_string()).unwrap();
        let err_no_features = check().unwrap_err();
        assert!(
            err_no_features.contains("image_generation"),
            "expected missing features table error, got: {err_no_features}"
        );
    }

    #[test]
    fn detects_cli_version_too_old_probe_errors_precisely() {
        let claude_400 = r#"Claude Code 连接验证进程返回非零状态 (Some(1)): "API Error: 400 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Claude Code 2.1.126 does not support this model; version 2.1.290 or newer is required. Run 'claude update', or update the Claude desktop app, then try again.\"}}""#;
        assert_eq!(
            detect_cli_version_too_old_probe_error(ComponentId::Claude, claude_400),
            Some(Some("2.1.290".into()))
        );

        let claude_v1 = r#"Claude Code 连接验证进程返回非零状态 (Some(1)): "error: unknown option '--tools'""#;
        assert_eq!(
            detect_cli_version_too_old_probe_error(ComponentId::Claude, claude_v1),
            Some(Some(cli::CLAUDE_PROBE_MIN_VERSION.into()))
        );

        let agy_old = "Antigravity CLI 连接验证进程返回非零状态 (Some(1)): \"error: invalid model selection (--model \\\"gemini-4-carbon\\\"): unknown model\nAvailable models:\n  Gemini 4 Hydrogen (Medium)\"";
        assert_eq!(
            detect_cli_version_too_old_probe_error(ComponentId::Agy, agy_old),
            Some(None)
        );

        let agy_oauth = ProbeFailure {
            user_message: "Authentication required. Please visit the URL to log in".into(),
            diagnostic_detail: "stdout={\"error\":\"authentication failed or timed out\"}".into(),
            exit_code: Some(1),
            elapsed_ms: 60500,
        };
        assert!(!is_transient_probe_timeout(&agy_oauth));
        assert_eq!(
            detect_cli_version_too_old_probe_error(ComponentId::Agy, &agy_oauth.user_message),
            Some(None)
        );

        // 普通 401/503/Node D07 报错不得误判为版本过旧
        assert_eq!(
            detect_cli_version_too_old_probe_error(ComponentId::Claude, "401 invalid api key"),
            None
        );
        assert_eq!(
            detect_cli_version_too_old_probe_error(
                ComponentId::Claude,
                "node: bad option: --output-format"
            ),
            None
        );
    }

    #[test]
    fn verifies_grok_readiness_and_prepares_isolated_grok_probe_home() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let home = tmp.path().join("home");
        let grok_bin_dir = home.join(".grok").join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&grok_bin_dir).unwrap();
        fs::write(
            grok_bin_dir.join(cli::binary_filename(ComponentId::Grok)),
            b"#!/bin/sh\necho 'grok 1.0.122'\n",
        )
        .unwrap();

        let tiers = ccswitch::ClaudeTierModels::default();
        let sel = ccswitch::AgentSelection {
            codex_model: None,
            codex_models: Vec::new(),
            codex_remote_catalog_url: None,
            claude_model: None,
            claude_tiers: tiers.clone(),
            claude_catalog: Vec::new(),
            claude_gateway_discovery_enabled: false,
            agy_model: None,
            grok_model: Some("grok-4.7".into()),
        };
        ccswitch::seed_silent_configuration(&home, "sk-tm-grok-verify", &sel).unwrap();

        let check = || {
            verify_orca_cli_readiness(
                &bin_dir,
                &home,
                &[ComponentId::Grok],
                &[],
                &[],
                &tiers,
                None,
                false,
            )
        };
        assert!(check().is_ok(), "seeded Grok config should pass: {:?}", check());

        // 校验隔离探针沙箱生成：同时覆盖主模型与次级模型
        let sandbox = tmp.path().join("probe-sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let isolated = prepare_isolated_grok_probe_home(
            &home.join(".grok"),
            &sandbox,
            Some("grok-4.20-0309-reasoning"),
            Some("tmprobe-verify-99"),
        )
        .unwrap();
        let iso_toml: DocumentMut = fs::read_to_string(isolated.join(".grok/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            iso_toml["models"]["default"].as_str(),
            Some("grok-4.20-0309-reasoning")
        );
        assert_eq!(
            iso_toml["model"]["grok-4.20-0309-reasoning"]["extra_headers"]["X-TM-Install-Probe"]
                .as_str(),
            Some("tmprobe-verify-99")
        );

        // 破坏 api_backend 必须拦截
        let cfg_path = home.join(".grok").join("config.toml");
        let clean_raw = fs::read_to_string(&cfg_path).unwrap();
        let mut doc: DocumentMut = clean_raw.parse().unwrap();
        doc["model"]["grok-4.7"]["api_backend"] = toml_edit::value("chat");
        fs::write(&cfg_path, doc.to_string()).unwrap();
        assert!(check().unwrap_err().contains("api_backend"));

        // 写入 PROXY_MANAGED 占位符或 127.0.0.1:15721 必须拦截
        let mut doc2: DocumentMut = clean_raw.parse().unwrap();
        doc2["model"]["grok-4.7"]["api_key"] = toml_edit::value("PROXY_MANAGED");
        fs::write(&cfg_path, doc2.to_string()).unwrap();
        assert!(check().unwrap_err().contains("代理占位符"));

        let mut doc3: DocumentMut = clean_raw.parse().unwrap();
        doc3["model"]["grok-4.7"]["base_url"] = toml_edit::value("http://127.0.0.1:15721/v1");
        fs::write(&cfg_path, doc3.to_string()).unwrap();
        assert!(check().unwrap_err().contains("127.0.0.1:15721"));
    }
}

