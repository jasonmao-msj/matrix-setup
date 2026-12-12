use crate::bundle::ComponentId;
use crate::diagnostics::Diagnostics;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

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

/// 使用客户端自身的持久化配置发起真实模型口令挑战。
pub async fn probe_agent_connection(id: ComponentId, binary: &Path) -> Result<(), String> {
    let dir = tempfile::Builder::new()
        .prefix("tm-probe-")
        .tempdir()
        .map_err(|e| format!("创建验证临时目录失败: {e}"))?;
    let challenge = format!("OK-{}", dir.path().file_name().unwrap().to_string_lossy());
    let prompt = format!("Reply with only {challenge}");

    let mut cmd = Command::new(binary);
    match id {
        ComponentId::Codex => {
            cmd.args([
                "exec",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--output-last-message",
                "reply.txt",
                &prompt,
            ]);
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
        }
        _ => return Err("桌面组件无需模型探针".into()),
    }

    cmd.current_dir(dir.path())
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let out = tokio::time::timeout(Duration::from_secs(65), cmd.output())
        .await
        .map_err(|_| format!("{} 模型连接验证超时", id.title()))?
        .map_err(|e| format!("启动 {} 验证进程失败: {e}", id.title()))?;

    if !out.status.success() {
        let raw_err = if !out.stderr.is_empty() {
            String::from_utf8_lossy(&out.stderr)
        } else {
            String::from_utf8_lossy(&out.stdout)
        };
        let brief = Diagnostics::excerpt(raw_err.trim(), None, 220);
        return Err(format!(
            "{} 连接验证进程返回非零状态 ({:?}): {}",
            id.title(),
            out.status.code(),
            brief
        ));
    }

    let reply = match id {
        ComponentId::Codex => fs::read_to_string(dir.path().join("reply.txt"))
            .map_err(|_| "未读取到 Codex 验证回执".to_string())?,
        ComponentId::Agy => {
            let doc: Value = serde_json::from_slice(&out.stdout)
                .map_err(|_| "解析 Antigravity JSON 响应失败".to_string())?;
            if !doc["error"].is_null() {
                let err_brief = Diagnostics::excerpt(&doc["error"].to_string(), None, 220);
                return Err(format!("Antigravity 返回接口错误: {err_brief}"));
            }
            doc["response"]
                .as_str()
                .ok_or_else(|| "Antigravity 响应缺少文本内容".to_string())?
                .to_owned()
        }
        _ => String::from_utf8_lossy(&out.stdout).into_owned(),
    };

    if reply.trim().contains(&challenge) {
        Ok(())
    } else {
        Err(format!("{} 模型口令回执不匹配", id.title()))
    }
}
