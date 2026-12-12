use crate::bundle::{ComponentId, OfflineBundle};
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::models;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::process::Command;

/// 触发 5% 兜底自愈层的故障上下文
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultContext {
    pub component: ComponentId,
    pub component_title: &'static str,
    pub stage: &'static str,
    pub deterministic_error: String,
    pub offline_artifact_path: PathBuf,
    pub expected_sha256: String,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub managed_bin_dir: PathBuf,
}

const DOCTOR_TIMEOUT: Duration = Duration::from_secs(120);

/// 原地从离线资源 `payload/codex` 拉起无头隔离沙箱中的 Codex CLI 进行限时排障。
/// 自愈触发、完成或失败均会将脱敏后的排障摘要（含 stdout/stderr 摘录、退出码与耗时）写入 `logs/setup.log`。
/// 自愈退出后，调用方**必须**重新执行独立确定性验证器复验。
pub async fn attempt_codex_repair(
    bundle: &OfflineBundle,
    fault: &FaultContext,
    api_key: &str,
    doctor_model: &str,
    log: &Diagnostics,
) -> Result<(), String> {
    let codex_src = bundle.ensure_artifact(ComponentId::Codex, |_| {}).await?;

    let sandbox = tempfile::Builder::new()
        .prefix("tm-codex-doctor-")
        .tempdir()
        .map_err(|e| format!("创建 Codex 隔离排障沙箱失败: {e}"))?;

    let codex_home = sandbox.path().join("codex-home");
    fs::create_dir_all(&codex_home).map_err(|e| format!("初始化排障配置目录失败: {e}"))?;

    // 将内置 Codex 二进制拷贝进沙箱并赋予可执行权限（Windows 辅助运行时如存在也一并同步）
    let bin_name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let doctor_bin = sandbox.path().join(bin_name);
    fs::copy(&codex_src, &doctor_bin)
        .map_err(|e| format!("准备内置 Codex 自愈引擎失败: {e}"))?;
    if let Some(src_dir) = codex_src.parent() {
        for helper in ["codex-command-runner.exe", "codex-windows-sandbox-setup.exe"] {
            let helper_src = src_dir.join(helper);
            if helper_src.is_file() {
                let _ = fs::copy(&helper_src, sandbox.path().join(helper));
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&doctor_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("赋予 Codex 自愈引擎执行权限失败: {e}"))?;
    }

    let base_url = models::effective_gateway_openai_v1();
    let config_toml = format!(
        "model_provider = \"token_matrix\"\nmodel = \"{doctor_model}\"\n\n[model_providers.token_matrix]\nname = \"Token Matrix\"\nbase_url = \"{base_url}\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n"
    );
    fs::write(codex_home.join("config.toml"), config_toml)
        .map_err(|e| format!("写入自愈沙箱 config.toml 失败: {e}"))?;
    let auth_json = serde_json::json!({ "OPENAI_API_KEY": api_key });
    fs::write(
        codex_home.join("auth.json"),
        serde_json::to_vec(&auth_json).unwrap_or_default(),
    )
    .map_err(|e| format!("写入自愈沙箱凭据失败: {e}"))?;

    let fault_json_path = sandbox.path().join("fault-context.json");
    fs::write(
        &fault_json_path,
        serde_json::to_vec_pretty(fault).unwrap_or_default(),
    )
    .map_err(|e| format!("写入故障上下文失败: {e}"))?;

    let prompt = format!(
        "你是 Token Matrix 安装助手的离线环境自愈引擎（Codex Doctor）。\
         确定性引擎在安装组件 `{}` (阶段 `{}`) 时遇到异常：`{}`。\
         当前目录 `fault-context.json` 中已提供完整上下文与**本地已校验 SHA-256 的离线制品绝对路径** `{}`。\
         严格约束：\
         1. 严禁从互联网下载任何二进制或安装包，只能使用 `fault-context.json` 中提供的本地离线文件；\
         2. 排查并修复阻碍安装的本机环境问题（如残留锁、目标目录占用、用户级解压安装参数），完成该组件在目标目录 `{}` 下的部署；\
         3. 严禁读取或打印任何密钥内容，完成后简短输出一行修复摘要并立即退出。",
        fault.component_title,
        fault.stage,
        fault.deterministic_error,
        fault.offline_artifact_path.display(),
        fault.managed_bin_dir.display()
    );

    log.write_stage(
        "WARN",
        "doctor.trigger",
        format!(
            "[Codex 自愈启动] 组件={} 阶段={} 模型={} 确定性异常={}",
            fault.component_title, fault.stage, doctor_model, fault.deterministic_error
        ),
        Some(api_key),
    );

    let started = Instant::now();
    let mut cmd = Command::new(&doctor_bin);
    cmd.current_dir(sandbox.path())
        .env("CODEX_HOME", &codex_home)
        .env("OPENAI_API_KEY", api_key)
        .stdin(std::process::Stdio::null())
        .args([
            "exec",
            "--skip-git-repo-check",
            "--dangerously-bypass-approvals-and-sandbox",
            &prompt,
        ])
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    let output = tokio::time::timeout(DOCTOR_TIMEOUT, cmd.output()).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match output {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!(
                "stdout={} stderr={}",
                stdout.trim(),
                stderr.trim()
            );
            log.record_task_summary(
                DoctorTaskRecord {
                    component: fault.component.as_str().to_owned(),
                    stage: fault.stage.to_owned(),
                    deterministic_error: fault.deterministic_error.clone(),
                    doctor_triggered: true,
                    doctor_model: Some(doctor_model.to_owned()),
                    outcome: "healed_pending_verify".into(),
                    exit_code: out.status.code(),
                    elapsed_ms,
                    summary: combined,
                },
                Some(api_key),
            );
            log.write_stage(
                "INFO",
                "doctor.done",
                format!(
                    "[Codex 自愈完成] {} 自愈进程成功退出 ({} ms)，移交确定性验证器独立复验",
                    fault.component_title, elapsed_ms
                ),
                Some(api_key),
            );
            Ok(())
        }
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!(
                "exit={:?} stdout={} stderr={}",
                out.status.code(),
                stdout.trim(),
                stderr.trim()
            );
            log.record_task_summary(
                DoctorTaskRecord {
                    component: fault.component.as_str().to_owned(),
                    stage: fault.stage.to_owned(),
                    deterministic_error: fault.deterministic_error.clone(),
                    doctor_triggered: true,
                    doctor_model: Some(doctor_model.to_owned()),
                    outcome: "failed".into(),
                    exit_code: out.status.code(),
                    elapsed_ms,
                    summary: combined,
                },
                Some(api_key),
            );
            let detail = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            let brief = Diagnostics::excerpt(detail, Some(api_key), 320);
            Err(format!(
                "Codex 自愈进程退出码 {:?}: {}",
                out.status.code(),
                brief
            ))
        }
        Ok(Err(e)) => {
            let msg = format!("启动内置 Codex 自愈进程失败: {e}");
            log.record_task_summary(
                DoctorTaskRecord {
                    component: fault.component.as_str().to_owned(),
                    stage: fault.stage.to_owned(),
                    deterministic_error: fault.deterministic_error.clone(),
                    doctor_triggered: true,
                    doctor_model: Some(doctor_model.to_owned()),
                    outcome: "spawn_error".into(),
                    exit_code: None,
                    elapsed_ms,
                    summary: msg.clone(),
                },
                Some(api_key),
            );
            Err(msg)
        }
        Err(_) => {
            let msg = format!(
                "Codex 自愈排障超时（>{} 秒），已安全终止沙箱进程",
                DOCTOR_TIMEOUT.as_secs()
            );
            log.record_task_summary(
                DoctorTaskRecord {
                    component: fault.component.as_str().to_owned(),
                    stage: fault.stage.to_owned(),
                    deterministic_error: fault.deterministic_error.clone(),
                    doctor_triggered: true,
                    doctor_model: Some(doctor_model.to_owned()),
                    outcome: "timeout".into(),
                    exit_code: None,
                    elapsed_ms,
                    summary: msg.clone(),
                },
                Some(api_key),
            );
            Err(msg)
        }
    }
}
