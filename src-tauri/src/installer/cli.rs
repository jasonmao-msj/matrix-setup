use crate::bundle::ComponentId;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct InstalledCli {
    pub id: ComponentId,
    pub binary_path: PathBuf,
    pub version: String,
}

pub fn binary_filename(id: ComponentId) -> &'static str {
    #[cfg(windows)]
    {
        match id {
            ComponentId::Codex => "codex.exe",
            ComponentId::Claude => "claude.exe",
            ComponentId::Agy => "agy.exe",
            _ => unreachable!("only CLI components use managed binary filenames"),
        }
    }
    #[cfg(not(windows))]
    {
        match id {
            ComponentId::Codex => "codex",
            ComponentId::Claude => "claude",
            ComponentId::Agy => "agy",
            _ => unreachable!("only CLI components use managed binary filenames"),
        }
    }
}

fn install_single_binary(
    verified_source: &Path,
    bin_dir: &Path,
    target_filename: &str,
    retired_prefix: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let target_path = bin_dir.join(target_filename);

    let mut stage = tempfile::NamedTempFile::new_in(bin_dir)
        .map_err(|e| format!("在 {} 创建暂存文件失败: {e}", bin_dir.display()))?;
    let mut src = fs::File::open(verified_source)
        .map_err(|e| format!("打开制品 {} 失败: {e}", verified_source.display()))?;
    io::copy(&mut src, &mut stage)
        .map_err(|e| format!("写入 {} 暂存文件失败: {e}", label))?;
    stage
        .as_file()
        .sync_all()
        .map_err(|e| format!("同步 {} 磁盘缓存失败: {e}", label))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置 {} 可执行权限失败: {e}", label))?;
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(stage.path())
            .output();
    }

    match stage.persist(&target_path) {
        Ok(_) => {}
        Err(persist_err) => {
            // Windows 上运行中的 .exe 无法直接覆盖，但 NTFS 允许同卷重命名活动文件。
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let retired = bin_dir.join(format!("{retired_prefix}.old.{ts}.exe"));
            if target_path.exists() && fs::rename(&target_path, &retired).is_ok() {
                persist_err
                    .file
                    .persist(&target_path)
                    .map_err(|e| format!("热替换运行中的 {} 失败: {e}", label))?;
            } else {
                return Err(format!(
                    "落盘 {} 至 {} 失败: {}",
                    label,
                    target_path.display(),
                    persist_err.error
                ));
            }
        }
    }

    Ok(target_path)
}

/// 将已校验的单文件二进制（及其伴随运行库）原子安装到受管目录。
/// Windows 专项保护：若目标 `.exe` 正在运行导致覆写被拒绝，先将其重命名为 `.old.<ts>.exe` 再原子落盘。
pub fn install_cli_binary(
    id: ComponentId,
    verified_source: &Path,
    bin_dir: &Path,
    version: &str,
) -> Result<InstalledCli, String> {
    install_cli_binary_with_companions(id, verified_source, &[], bin_dir, version)
}

/// 安装主 CLI 二进制及显式声明的伴随运行库；若清单声明的伴随文件在源目录缺失则明确报错。
pub fn install_cli_binary_with_companions(
    id: ComponentId,
    verified_source: &Path,
    companion_filenames: &[String],
    bin_dir: &Path,
    version: &str,
) -> Result<InstalledCli, String> {
    fs::create_dir_all(bin_dir)
        .map_err(|e| format!("创建目录 {} 失败: {e}", bin_dir.display()))?;
    let target_path = install_single_binary(
        verified_source,
        bin_dir,
        binary_filename(id),
        id.as_str(),
        id.title(),
    )?;

    if let Some(src_dir) = verified_source.parent() {
        let mut installed_helpers: Vec<String> = Vec::new();
        for helper in companion_filenames {
            let helper_src = src_dir.join(helper);
            if !helper_src.is_file() {
                return Err(format!(
                    "缺少 {} 伴随运行库 {}",
                    id.title(),
                    helper
                ));
            }
            let prefix = helper.trim_end_matches(".exe");
            install_single_binary(&helper_src, bin_dir, helper, prefix, helper)?;
            installed_helpers.push(helper.clone());
        }

        // 兼容旧清单未声明 companions 时的 Codex 伴随运行库兜底拷贝
        if id == ComponentId::Codex {
            for helper in [
                "codex-code-mode-host.exe",
                "codex-code-mode-host",
                "codex-command-runner.exe",
                "codex-windows-sandbox-setup.exe",
            ] {
                if installed_helpers.iter().any(|h| h == helper) {
                    continue;
                }
                let helper_src = src_dir.join(helper);
                if helper_src.is_file() {
                    let prefix = helper.trim_end_matches(".exe");
                    install_single_binary(&helper_src, bin_dir, helper, prefix, helper)?;
                }
            }
        }
    }

    Ok(InstalledCli {
        id,
        binary_path: target_path,
        version: version.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_cli_install_and_idempotent_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("codex-payload");
        let bin = tmp.path().join("bin");
        fs::write(&src, b"binary-v1").unwrap();

        let first = install_cli_binary(ComponentId::Codex, &src, &bin, "0.177.3").unwrap();
        assert_eq!(fs::read(&first.binary_path).unwrap(), b"binary-v1");

        fs::write(&src, b"binary-v2").unwrap();
        let second = install_cli_binary(ComponentId::Codex, &src, &bin, "0.178.0").unwrap();
        assert_eq!(fs::read(&second.binary_path).unwrap(), b"binary-v2");
    }

    #[test]
    fn installs_codex_companions_atomically_and_errors_when_declared_companion_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("cache");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&src_dir).unwrap();
        let main_src = src_dir.join("codex.exe");
        fs::write(&main_src, b"codex-bin").unwrap();
        fs::write(src_dir.join("codex-code-mode-host.exe"), b"host-bin").unwrap();

        let companions = vec!["codex-code-mode-host.exe".to_owned()];
        install_cli_binary_with_companions(
            ComponentId::Codex,
            &main_src,
            &companions,
            &bin_dir,
            "0.177.3",
        )
        .unwrap();
        assert_eq!(
            fs::read(bin_dir.join("codex-code-mode-host.exe")).unwrap(),
            b"host-bin"
        );

        let missing = vec!["codex-missing-helper.exe".to_owned()];
        let err = install_cli_binary_with_companions(
            ComponentId::Codex,
            &main_src,
            &missing,
            &bin_dir,
            "0.177.3",
        )
        .unwrap_err();
        assert!(err.contains("codex-missing-helper.exe"));
    }
}
