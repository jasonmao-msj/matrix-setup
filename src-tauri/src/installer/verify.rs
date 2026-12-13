use crate::bundle::ComponentId;
use crate::diagnostics::Diagnostics;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;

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
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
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

fn expected_config_path(id: ComponentId, home_dir: &Path) -> Option<PathBuf> {
    match id {
        ComponentId::Codex => Some(home_dir.join(".codex").join("config.toml")),
        ComponentId::Claude => Some(home_dir.join(".claude").join("settings.json")),
        ComponentId::Agy => Some(home_dir.join(".gemini").join("config").join("config.json")),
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
    format!(
        "bin={} model={} cfg={} proxy={}",
        bin_safe,
        model_hint.unwrap_or("default"),
        cfg_info,
        proxy
    )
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

/// 使用客户端自身的持久化配置发起真实模型口令挑战，并返回可供诊断上报的完整脱敏元数据。
pub async fn probe_agent_connection(
    id: ComponentId,
    binary: &Path,
    api_key: Option<&str>,
    model_hint: Option<&str>,
    home_dir: &Path,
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
    let challenge = format!("OK-{}", dir.path().file_name().unwrap().to_string_lossy());
    let prompt = format!("Reply with only {challenge}");

    let explicit_model = model_hint.map(str::trim).filter(|m| !m.is_empty());
    let mut cmd = Command::new(binary);
    let outer_timeout = match id {
        ComponentId::Codex => {
            cmd.args([
                "exec",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--output-last-message",
                "reply.txt",
            ]);
            if let Some(model) = explicit_model {
                cmd.args(["--model", model]);
            }
            cmd.arg(&prompt);
            Duration::from_secs(65)
        }
        ComponentId::Claude => {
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
            cmd.env("GEMINI_CLI_TRUST_WORKSPACE", "true");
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
        let brief = Diagnostics::excerpt(raw_err, api_key, 220);
        return Err(make_fail(
            format!(
                "{} 连接验证进程返回非零状态 ({:?}): {}",
                id.title(),
                exit_code,
                brief
            ),
            exit_code,
            io_diag,
        ));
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
        Err(make_fail(
            format!("{} 模型口令回执不匹配", id.title()),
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
        "insufficient_quota",
        "验证超时",
        "timeout=",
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
    }
}

