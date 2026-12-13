use crate::bundle::{ComponentId, OfflineBundle};
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::models;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;

/// 单次异常最多允许 Codex AI 自愈引擎迭代修复的轮次（绝不一次失败就放弃）。
pub const MAX_REPAIR_ROUNDS: u32 = 3;

const ROUND_TIMEOUT: Duration = Duration::from_secs(120);
const CODEX_DOWNLOAD_RETRIES: u32 = 3;

/// 当前安装进度快照中的单组件状态，供 Codex AI 完整感知整体进度。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentProgressBrief {
    pub id: String,
    pub title: String,
    pub status: String,
    pub version: Option<String>,
    pub selected_model: Option<String>,
    pub install_path: Option<String>,
    pub detail: String,
}

/// 每一轮 AI 尝试的留痕，传递给后续轮次，强迫 AI 基于最新确定性验证结果调整方案。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairAttemptRecord {
    pub round: u32,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub ai_summary: String,
    pub verifier_error: String,
}

/// 触发 Codex AI 兜底自愈层的完整故障上下文（落盘为 `fault-context.json`，全量脱敏）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultContext {
    pub component: ComponentId,
    pub component_title: &'static str,
    pub stage: &'static str,
    pub goal: String,
    pub acceptance_criteria: Vec<String>,
    pub deterministic_error: String,
    pub offline_artifact_path: Option<PathBuf>,
    pub expected_sha256: Option<String>,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub managed_bin_dir: PathBuf,
    pub home_dir: PathBuf,
    pub log_file_path: Option<PathBuf>,
    pub recent_log_file: String,
    pub install_progress: Vec<ComponentProgressBrief>,
    pub round: u32,
    pub max_rounds: u32,
    pub previous_attempts: Vec<RepairAttemptRecord>,
}

fn codex_bin_filename() -> &'static str {
    if cfg!(windows) {
        "codex.exe"
    } else {
        "codex"
    }
}

/// 优先保证 Codex 自愈引擎自身二进制可用：
/// 1. 优先从离线包或本地缓存 / 多源加速下载（带最多 3 次指数退避重试）获取已验签的 Codex；
/// 2. 若网络/缓存暂时不可用，兜底复用受管目录中已安装的可用 `codex` 二进制，尽量保障 AI 自愈永不失能。
pub async fn resolve_doctor_binary(
    bundle: &OfflineBundle,
    managed_bin_dir: &Path,
) -> Result<PathBuf, String> {
    let mut last_err = String::new();
    for attempt in 1..=CODEX_DOWNLOAD_RETRIES {
        match bundle.ensure_artifact(ComponentId::Codex, |_| {}).await {
            Ok(path) if path.is_file() => return Ok(path),
            Ok(path) => {
                last_err = format!("Codex 制品路径不存在: {}", path.display());
            }
            Err(err) => {
                last_err = err;
            }
        }
        if attempt < CODEX_DOWNLOAD_RETRIES {
            tokio::time::sleep(Duration::from_millis(800 * u64::from(attempt))).await;
        }
    }

    let installed_fallback = managed_bin_dir.join(codex_bin_filename());
    if installed_fallback.is_file() {
        return Ok(installed_fallback);
    }

    Err(format!("未能准备 Codex 自愈引擎: {last_err}"))
}

fn prepare_sandbox_environment(
    codex_src: &Path,
    sandbox_root: &Path,
    api_key: &str,
    doctor_model: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let codex_home = sandbox_root.join("codex-home");
    fs::create_dir_all(&codex_home).map_err(|e| format!("初始化排障配置目录失败: {e}"))?;

    let doctor_bin = sandbox_root.join(codex_bin_filename());
    fs::copy(codex_src, &doctor_bin)
        .map_err(|e| format!("准备 Codex 自愈引擎副本失败: {e}"))?;

    if let Some(src_dir) = codex_src.parent() {
        for helper in [
            "codex-code-mode-host.exe",
            "codex-code-mode-host",
            "codex-command-runner.exe",
            "codex-windows-sandbox-setup.exe",
        ] {
            let helper_src = src_dir.join(helper);
            if helper_src.is_file() {
                let helper_dst = sandbox_root.join(helper);
                if fs::copy(&helper_src, &helper_dst).is_ok() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&helper_dst, fs::Permissions::from_mode(0o755));
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&doctor_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("赋予 Codex 自愈引擎执行权限失败: {e}"))?;
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(&doctor_bin)
            .output();
    }

    let base_url = models::effective_gateway_openai_v1();
    let config_toml = format!(
        "model_provider = \"token_matrix\"\n\
         model = \"{doctor_model}\"\n\
         cli_auth_credentials_store = \"file\"\n\n\
         [model_providers.token_matrix]\n\
         name = \"Token Matrix\"\n\
         base_url = \"{base_url}\"\n\
         wire_api = \"responses\"\n\
         requires_openai_auth = true\n"
    );
    fs::write(codex_home.join("config.toml"), config_toml)
        .map_err(|e| format!("写入自愈沙箱 config.toml 失败: {e}"))?;

    let auth_json = serde_json::json!({
        "auth_mode": "apikey",
        "OPENAI_API_KEY": api_key,
    });
    fs::write(
        codex_home.join("auth.json"),
        serde_json::to_vec(&auth_json).unwrap_or_default(),
    )
    .map_err(|e| format!("写入自愈沙箱凭据失败: {e}"))?;

    Ok((doctor_bin, codex_home))
}

fn build_round_prompt(fault: &FaultContext) -> String {
    let artifact_clause = match &fault.offline_artifact_path {
        Some(path) => format!(
            "- 本地已校验制品路径：`{}`（如需重新安装或落盘，必须优先使用此本地文件，禁止随意下载来源不明的第三方包）\n",
            path.display()
        ),
        None => "- 当前阶段尚无本地成品（如为下载/网络/环境异常，请排查系统代理、缓存目录权限、磁盘或锁占后恢复可用环境，不要伪造目标二进制）\n".to_owned(),
    };

    let log_clause = match &fault.log_file_path {
        Some(path) => format!(
            "- 完整安装日志路径：`{}`；同时当前沙箱内 `recent-install.log` 保存了最新脱敏日志快照\n",
            path.display()
        ),
        None => "- 当前沙箱内 `recent-install.log` 保存了最新脱敏安装日志快照\n".to_owned(),
    };

    let criteria_lines = if fault.acceptance_criteria.is_empty() {
        "  1. 修复触发本次报错的真实根因，使安装流程可继续通过确定性验证".to_owned()
    } else {
        fault
            .acceptance_criteria
            .iter()
            .enumerate()
            .map(|(i, item)| format!("  {}. {}", i + 1, item))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let retry_clause = if fault.round > 1 {
        format!(
            "\n重要：当前已是第 {}/{} 轮自愈尝试！请务必先阅读 `fault-context.json` 中的 `previousAttempts`，\
             查看前面每一轮的 `verifierError` 与 `aiSummary`。\
             严禁重复上一轮已经失败的同一操作，必须基于新的验证失败信息深入定位真正根因并换方案彻底解决！\n",
            fault.round, fault.max_rounds
        )
    } else {
        String::new()
    };

    format!(
        "你是 Token Matrix 桌面安装器的 AI 兜底自愈引擎（Codex Doctor），当前为第 {}/{} 轮排障。\n\
         \n\
         【要解决的目标】\n\
         - 组件：{}（阶段：`{}`）\n\
         - 最终目标：{}\n\
         - 当前最新确定性报错：`{}`\n\
         \n\
         【退出后确定性验证器会立刻执行的硬验收条件】\n\
         {}\n\
         \n\
         【你可以查看的现场信息】\n\
         - `fault-context.json`：包含全部组件实时安装进度（`installProgress`）、历史尝试记录（`previousAttempts`）、受管目录 `{}`、用户主目录 `{}`\n\
         {}{}{}\
         \n\
         【严格约束】\n\
         1. 直接在本机实际排查并动手修复根因（例如清理残留进程锁、修复目录/文件权限、修复损坏配置冲突、排除异常代理/环境变量/第三方 MCP 干扰、或使用本地制品完成部署）；\n\
         2. 严禁修改、读取或输出任何 API Key / Token / 密码明文；\n\
         3. 严禁通过写假文件、空脚本或跳过检查来伪造成功，你的改动退出后会立即由独立的确定性验证器真实验收；\n\
         4. 完成后简明输出你定位到的根因与已执行的修复步骤，然后退出。",
        fault.round,
        fault.max_rounds,
        fault.component_title,
        fault.stage,
        fault.goal,
        fault.deterministic_error,
        criteria_lines,
        fault.managed_bin_dir.display(),
        fault.home_dir.display(),
        log_clause,
        artifact_clause,
        retry_clause
    )
}

fn is_doctor_auth_fatal(stderr: &str, stdout: &str) -> bool {
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    (combined.contains("401") || combined.contains("unauthorized"))
        && (combined.contains("invalid_api_key")
            || combined.contains("invalid api key")
            || combined.contains("authentication failed"))
}

/// 多轮闭环自愈引擎：
/// - 最多迭代 `MAX_REPAIR_ROUNDS` 轮（默认 3 轮），绝不一次失败就放弃；
/// - 每一轮均向 Codex AI 暴露实时安装进度、完整日志路径、清晰目标、硬验收条件及过往各轮验证失败记录；
/// - 每一轮 AI 执行完毕后，**必须**交由独立确定性验证器 `verify_fn` 复验，复验通过即立刻返回成功，未通过则把新的验证报错回喂给下一轮继续修复。
pub async fn repair_with_codex_loop<T, P, R, F, Fut>(
    bundle: &OfflineBundle,
    base_fault: FaultContext,
    api_key: &str,
    doctor_model: &str,
    log: &Diagnostics,
    progress_provider: P,
    on_round_start: R,
    verify_fn: F,
) -> Result<T, String>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    R: Fn(u32, u32),
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let codex_src = resolve_doctor_binary(bundle, &base_fault.managed_bin_dir).await?;
    repair_with_codex_loop_using_binary(
        &codex_src,
        base_fault,
        api_key,
        doctor_model,
        log,
        progress_provider,
        on_round_start,
        verify_fn,
    )
    .await
}

pub async fn repair_with_codex_loop_using_binary<T, P, R, F, Fut>(
    codex_binary_src: &Path,
    mut fault: FaultContext,
    api_key: &str,
    doctor_model: &str,
    log: &Diagnostics,
    progress_provider: P,
    on_round_start: R,
    mut verify_fn: F,
) -> Result<T, String>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    R: Fn(u32, u32),
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let sandbox = tempfile::Builder::new()
        .prefix("tm-codex-doctor-")
        .tempdir()
        .map_err(|e| format!("创建 Codex 隔离排障沙箱失败: {e}"))?;

    let (doctor_bin, codex_home) =
        prepare_sandbox_environment(codex_binary_src, sandbox.path(), api_key, doctor_model)?;

    let max_rounds = fault.max_rounds.max(1);
    fault.max_rounds = max_rounds;
    fault.recent_log_file = "recent-install.log".into();

    let mut current_error = Diagnostics::redact(&fault.deterministic_error, Some(api_key));
    let mut history: Vec<RepairAttemptRecord> = Vec::new();
    let total_started = Instant::now();

    for round in 1..=max_rounds {
        on_round_start(round, max_rounds);

        fault.round = round;
        fault.deterministic_error = current_error.clone();
        fault.install_progress = progress_provider();
        fault.previous_attempts = history.clone();

        let recent_logs = log.report_logs(Some(api_key));
        let _ = fs::write(sandbox.path().join("recent-install.log"), recent_logs);

        let fault_json_path = sandbox.path().join("fault-context.json");
        fs::write(
            &fault_json_path,
            serde_json::to_vec_pretty(&fault).unwrap_or_default(),
        )
        .map_err(|e| format!("写入故障上下文失败: {e}"))?;

        let prompt = build_round_prompt(&fault);
        let summary_file = sandbox.path().join(format!("round-{round}-summary.txt"));

        log.write_stage(
            "WARN",
            "doctor.trigger",
            format!(
                "[Codex 自愈 第 {round}/{max_rounds} 轮] 组件={} 阶段={} 模型={} 当前异常={}",
                fault.component_title,
                fault.stage,
                doctor_model,
                Diagnostics::excerpt(&current_error, Some(api_key), 240)
            ),
            Some(api_key),
        );

        let round_started = Instant::now();
        let mut cmd = Command::new(&doctor_bin);
        for var in [
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_ORG_ID",
            "OPENAI_PROJECT",
            "CODEX_API_KEY",
        ] {
            cmd.env_remove(var);
        }
        cmd.current_dir(sandbox.path())
            .env("CODEX_HOME", &codex_home)
            .stdin(std::process::Stdio::null())
            .args([
                "exec",
                "--skip-git-repo-check",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "cli_auth_credentials_store=\"file\"",
                "--output-last-message",
            ])
            .arg(&summary_file)
            .arg(&prompt)
            .kill_on_drop(true);

        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

        let output = tokio::time::timeout(ROUND_TIMEOUT, cmd.output()).await;
        let elapsed_ms = round_started.elapsed().as_millis() as u64;

        let (exit_code, ai_summary, fatal_auth) = match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let summary_from_file = fs::read_to_string(&summary_file)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let raw_summary = summary_from_file.unwrap_or_else(|| {
                    if !stdout.trim().is_empty() {
                        stdout.trim().to_owned()
                    } else {
                        stderr.trim().to_owned()
                    }
                });
                let safe_summary = Diagnostics::excerpt(&raw_summary, Some(api_key), 500);
                let auth_dead = !out.status.success() && is_doctor_auth_fatal(&stderr, &stdout);
                (out.status.code(), safe_summary, auth_dead)
            }
            Ok(Err(e)) => {
                let msg = format!("启动 Codex 自愈进程失败: {e}");
                log.record_task_summary(
                    DoctorTaskRecord {
                        component: fault.component.as_str().to_owned(),
                        stage: fault.stage.to_owned(),
                        deterministic_error: current_error.clone(),
                        doctor_triggered: true,
                        doctor_model: Some(doctor_model.to_owned()),
                        outcome: "spawn_error".into(),
                        exit_code: None,
                        elapsed_ms,
                        summary: msg.clone(),
                    },
                    Some(api_key),
                );
                return Err(msg);
            }
            Err(_) => (
                None,
                format!("本轮排障超时（>{} 秒）", ROUND_TIMEOUT.as_secs()),
                false,
            ),
        };

        // 无论 AI 进程退出码如何，均交给独立确定性验证器真实验收（防止误判或漏掉已完成修复）
        match verify_fn(round).await {
            Ok(verified) => {
                log.record_task_summary(
                    DoctorTaskRecord {
                        component: fault.component.as_str().to_owned(),
                        stage: fault.stage.to_owned(),
                        deterministic_error: fault.deterministic_error.clone(),
                        doctor_triggered: true,
                        doctor_model: Some(doctor_model.to_owned()),
                        outcome: "healed".into(),
                        exit_code,
                        elapsed_ms: total_started.elapsed().as_millis() as u64,
                        summary: format!(
                            "第 {round}/{max_rounds} 轮自愈后通过确定性复验 | {}",
                            ai_summary
                        ),
                    },
                    Some(api_key),
                );
                log.write_stage(
                    "INFO",
                    "doctor.done",
                    format!(
                        "[Codex 自愈成功] {} 在第 {round}/{max_rounds} 轮通过独立确定性复验 ({} ms)",
                        fault.component_title,
                        total_started.elapsed().as_millis()
                    ),
                    Some(api_key),
                );
                return Ok(verified);
            }
            Err(verify_err) => {
                let safe_verify_err = Diagnostics::redact(&verify_err, Some(api_key));
                history.push(RepairAttemptRecord {
                    round,
                    elapsed_ms,
                    exit_code,
                    ai_summary: ai_summary.clone(),
                    verifier_error: safe_verify_err.clone(),
                });
                current_error = safe_verify_err.clone();

                log.write_stage(
                    "WARN",
                    "doctor.round_retry",
                    format!(
                        "[Codex 自愈 第 {round}/{max_rounds} 轮未通过复验] component={} exit={:?} ({}ms) ai={} verify_err={}",
                        fault.component.as_str(),
                        exit_code,
                        elapsed_ms,
                        Diagnostics::excerpt(&ai_summary, Some(api_key), 220),
                        Diagnostics::excerpt(&safe_verify_err, Some(api_key), 260),
                    ),
                    Some(api_key),
                );

                if fatal_auth {
                    let msg = format!(
                        "Codex 自愈引擎本身鉴权失败（第 {round} 轮，可能是账号凭证已失效）: {safe_verify_err}"
                    );
                    log.record_task_summary(
                        DoctorTaskRecord {
                            component: fault.component.as_str().to_owned(),
                            stage: fault.stage.to_owned(),
                            deterministic_error: safe_verify_err,
                            doctor_triggered: true,
                            doctor_model: Some(doctor_model.to_owned()),
                            outcome: "doctor_auth_failed".into(),
                            exit_code,
                            elapsed_ms: total_started.elapsed().as_millis() as u64,
                            summary: msg.clone(),
                        },
                        Some(api_key),
                    );
                    return Err(msg);
                }
            }
        }
    }

    let final_summary = history
        .iter()
        .map(|h| {
            format!(
                "R{}(exit={:?}): {}",
                h.round,
                h.exit_code,
                Diagnostics::excerpt(&h.verifier_error, Some(api_key), 180)
            )
        })
        .collect::<Vec<_>>()
        .join(" -> ");
    let final_err = format!(
        "经 {max_rounds} 轮 AI 自愈仍未通过确定性验证: {}",
        Diagnostics::excerpt(&current_error, Some(api_key), 260)
    );
    log.record_task_summary(
        DoctorTaskRecord {
            component: fault.component.as_str().to_owned(),
            stage: fault.stage.to_owned(),
            deterministic_error: current_error,
            doctor_triggered: true,
            doctor_model: Some(doctor_model.to_owned()),
            outcome: "exhausted".into(),
            exit_code: history.last().and_then(|h| h.exit_code),
            elapsed_ms: total_started.elapsed().as_millis() as u64,
            summary: format!("{final_err} | {final_summary}"),
        },
        Some(api_key),
    );
    Err(final_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_round_repair_passes_progress_logs_and_previous_attempts_until_verified() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let target_marker = tmp.path().join("fixed.flag");
        let log_file = tmp.path().join("setup.log");
        fs::write(&log_file, "initial setup log line\n").unwrap();

        // 构造一个模拟 codex 可执行脚本：
        // - 第 1 轮校验 fault-context.json 含有 goal/acceptanceCriteria/logFilePath/installProgress 且 recent-install.log 存在，但故意不创建 fixed.flag；
        // - 第 2 轮校验 previousAttempts.len() == 1 且包含第 1 轮 verifierError，然后真正创建 fixed.flag。
        let mock_codex = tmp.path().join("mock-codex");
        let script = format!(
            r#"#!/bin/sh
set -e
out_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--output-last-message" ]; then
    shift
    out_file="$1"
  fi
  shift
done
test -f fault-context.json
test -f recent-install.log
round=$(python3 -c 'import json; d=json.load(open("fault-context.json")); assert d["goal"]; assert len(d["acceptanceCriteria"]) >= 1; assert d["logFilePath"]; assert len(d["installProgress"]) == 1; print(d["round"])')
if [ "$round" = "1" ]; then
  if [ -n "$out_file" ]; then printf "Round 1 inspected logs, need another pass" > "$out_file"; fi
  exit 0
fi
python3 -c 'import json; d=json.load(open("fault-context.json")); assert len(d["previousAttempts"]) == 1; assert "round-1-still-broken" in d["previousAttempts"][0]["verifierError"]'
printf "fixed-in-round-2" > "{}"
if [ -n "$out_file" ]; then printf "Round 2 fixed root cause" > "$out_file"; fi
exit 0
"#,
            target_marker.display()
        );
        fs::write(&mock_codex, script).unwrap();
        fs::set_permissions(&mock_codex, fs::Permissions::from_mode(0o755)).unwrap();

        let diag = Diagnostics::in_memory();
        diag.record("mock install log entry", None);

        let fault = FaultContext {
            component: ComponentId::Agy,
            component_title: "Antigravity CLI",
            stage: "verify_probe",
            goal: "使 Antigravity CLI 通过连通性验证".into(),
            acceptance_criteria: vec!["fixed.flag 落盘且内容正确".into()],
            deterministic_error: "initial deterministic failure".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: tmp.path().to_path_buf(),
            home_dir: tmp.path().to_path_buf(),
            log_file_path: Some(log_file),
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: MAX_REPAIR_ROUNDS,
            previous_attempts: Vec::new(),
        };

        let rounds_seen = Arc::new(AtomicU32::new(0));
        let rounds_seen_cb = Arc::clone(&rounds_seen);
        let marker_for_verify = target_marker.clone();

        let result = repair_with_codex_loop_using_binary(
            &mock_codex,
            fault,
            "sk-doctor-test-key",
            "gpt-5.3-codex",
            &diag,
            || {
                vec![ComponentProgressBrief {
                    id: "agy".into(),
                    title: "Antigravity CLI".into(),
                    status: "healing".into(),
                    version: Some("1.5.23".into()),
                    selected_model: Some("gemini-4-carbon".into()),
                    install_path: None,
                    detail: "修复中".into(),
                }]
            },
            move |r, _| {
                rounds_seen_cb.store(r, Ordering::SeqCst);
            },
            move |round| {
                let marker = marker_for_verify.clone();
                async move {
                    if marker.is_file() {
                        Ok(fs::read_to_string(&marker).unwrap())
                    } else {
                        Err(format!("round-{round}-still-broken"))
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(result, "fixed-in-round-2");
        assert_eq!(rounds_seen.load(Ordering::SeqCst), 2);
        let last = diag.last_task().unwrap();
        assert_eq!(last.outcome, "healed");
        assert!(last.summary.contains("第 2/3 轮"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_after_max_rounds_when_verifier_never_passes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let mock_codex = tmp.path().join("mock-codex-fail");
        fs::write(&mock_codex, "#!/bin/sh\necho tried\nexit 0\n").unwrap();
        fs::set_permissions(&mock_codex, fs::Permissions::from_mode(0o755)).unwrap();

        let diag = Diagnostics::in_memory();
        let fault = FaultContext {
            component: ComponentId::Codex,
            component_title: "Codex CLI",
            stage: "install_cli",
            goal: "完成 Codex 安装".into(),
            acceptance_criteria: vec!["codex --version 通过".into()],
            deterministic_error: "disk full".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: tmp.path().to_path_buf(),
            home_dir: tmp.path().to_path_buf(),
            log_file_path: None,
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: 3,
            previous_attempts: Vec::new(),
        };

        let verify_calls = Arc::new(AtomicU32::new(0));
        let vc = Arc::clone(&verify_calls);
        let err = repair_with_codex_loop_using_binary(
            &mock_codex,
            fault,
            "sk-test",
            "gpt-5.3-codex",
            &diag,
            Vec::new,
            |_, _| {},
            move |round| {
                let vc = Arc::clone(&vc);
                async move {
                    vc.fetch_add(1, Ordering::SeqCst);
                    Err::<(), String>(format!("still failing on round {round}"))
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(verify_calls.load(Ordering::SeqCst), 3);
        assert!(err.contains("经 3 轮 AI 自愈"));
        assert_eq!(diag.last_task().unwrap().outcome, "exhausted");
    }
}
