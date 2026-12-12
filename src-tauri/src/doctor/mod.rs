//! 5% 异常兜底自愈层（Codex-as-Doctor）
//!
//! 仅当 95% 确定性安装内核遭遇环境阻塞时触发：
//! 1. 直接原地拉起离线包内置的原生 `payload/codex/codex(.exe)`（免安装、零外部依赖）。
//! 2. 使用一次性临时 `CODEX_HOME` 隔离配置，绝不触碰用户真实的 `~/.codex`。
//! 3. 传入结构化 `FaultContext` 与本地离线制品路径，严禁公网重下安装包，限时 90 秒熔断。
//! 4. 退出后不采信 AI 口头成功声明，必须交回 `installer` 确定性验证器复验。

use crate::bundle::{ComponentId, OfflineBundle};
use crate::diagnostics::Diagnostics;
use crate::installer::ccswitch::GATEWAY_OPENAI_V1;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const DOCTOR_TIMEOUT_SECS: u64 = 90;

#[derive(Debug, Serialize)]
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

pub async fn attempt_codex_repair(
    bundle: &OfflineBundle,
    fault: &FaultContext,
    api_key: &str,
    doctor_model: &str,
    log: &Diagnostics,
) -> Result<(), String> {
    if bundle.manifest.stub {
        return Err("开发占位离线包模式下跳过真实 Codex CLI 自愈进程".into());
    }

    let codex_bin = bundle.builtin_codex_doctor_binary()?;
    let sandbox_dir = tempfile::Builder::new()
        .prefix("tm-codex-doctor-")
        .tempdir()
        .map_err(|e| format!("创建 Codex 自愈隔离工作区失败: {e}"))?;

    let codex_home = sandbox_dir.path().join("codex-home");
    let work_dir = sandbox_dir.path().join("workspace");
    fs::create_dir_all(&codex_home)
        .and_then(|_| fs::create_dir_all(&work_dir))
        .map_err(|e| format!("初始化 Codex 隔离目录失败: {e}"))?;

    let config_toml = format!(
        r#"model = "{doctor_model}"
model_provider = "token_matrix_doctor"

[model_providers.token_matrix_doctor]
name = "Token Matrix Doctor"
base_url = "{GATEWAY_OPENAI_V1}"
env_key = "TM_DOCTOR_API_KEY"
wire_api = "responses"
"#
    );
    fs::write(codex_home.join("config.toml"), config_toml)
        .map_err(|e| format!("写入隔离 config.toml 失败: {e}"))?;

    let fault_path = work_dir.join("fault-context.json");
    fs::write(
        &fault_path,
        serde_json::to_vec_pretty(fault).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写入故障快照失败: {e}"))?;

    let prompt = format!(
        "你是 Token Matrix 离线安装急救引擎。请读取当前目录下的 fault-context.json。\
         确定性安装器在安装组件 `{}` 时于阶段 `{}` 失败。\
         铁律：1. 严禁从互联网下载任何安装包，必须仅使用 offlineArtifactPath 指向的本地已校验制品完成部署；\
         2. 仅解除当前环境阻塞（如清理损坏残留、修复用户级目录权限或选用备用用户目录），严禁删除用户无关文件；\
         3. 修复完成后立即退出，宿主将执行独立确定性核验。",
        fault.component_title, fault.stage
    );

    log.record(
        format!(
            "[Codex 自愈] 已在隔离沙箱唤醒内置 Codex CLI，正在排障 {}...",
            fault.component_title
        ),
        Some(api_key),
    );

    let mut cmd = Command::new(&codex_bin);
    cmd.args([
        "exec",
        "--json",
        "--ephemeral",
        "--skip-git-repo-check",
        "--sandbox",
        "danger-full-access",
        &prompt,
    ])
    .current_dir(&work_dir)
    .env("CODEX_HOME", &codex_home)
    .env("TM_DOCTOR_API_KEY", api_key)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动内置 Codex CLI 自愈进程失败: {e}"))?;

    let stdout = child.stdout.take();
    let log_clone = log.clone();
    let key_owned = api_key.to_owned();
    let reader_task = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) {
                    if let Some(kind) = event.get("type").and_then(|v| v.as_str()) {
                        log_clone.record(format!("[Codex 自愈事件] {kind}"), Some(&key_owned));
                    }
                }
            }
        }
    });

    let status = tokio::time::timeout(Duration::from_secs(DOCTOR_TIMEOUT_SECS), child.wait())
        .await
        .map_err(|_| format!("Codex CLI 自愈超过 {DOCTOR_TIMEOUT_SECS}s 时间预算，已安全熔断"))?
        .map_err(|e| format!("等待 Codex CLI 自愈进程失败: {e}"))?;

    let _ = reader_task.await;

    if !status.success() {
        return Err(format!("Codex CLI 自愈进程返回非零退出码: {:?}", status.code()));
    }
    Ok(())
}
