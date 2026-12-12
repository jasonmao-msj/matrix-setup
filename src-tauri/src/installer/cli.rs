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

/// 将已校验的离线单文件二进制原子安装到受管目录。
/// Windows 专项保护：若目标 `.exe` 正在运行导致覆写被拒绝，先将其重命名为 `.old.<ts>.exe` 再原子落盘。
pub fn install_cli_binary(
    id: ComponentId,
    verified_source: &Path,
    bin_dir: &Path,
    version: &str,
) -> Result<InstalledCli, String> {
    fs::create_dir_all(bin_dir)
        .map_err(|e| format!("创建目录 {} 失败: {e}", bin_dir.display()))?;
    let target_path = bin_dir.join(binary_filename(id));

    let mut stage = tempfile::NamedTempFile::new_in(bin_dir)
        .map_err(|e| format!("在 {} 创建暂存文件失败: {e}", bin_dir.display()))?;
    let mut src = fs::File::open(verified_source)
        .map_err(|e| format!("打开离线制品 {} 失败: {e}", verified_source.display()))?;
    io::copy(&mut src, &mut stage)
        .map_err(|e| format!("写入 {} 暂存文件失败: {e}", id.title()))?;
    stage
        .as_file()
        .sync_all()
        .map_err(|e| format!("同步 {} 磁盘缓存失败: {e}", id.title()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置 {} 可执行权限失败: {e}", id.title()))?;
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
            let retired = bin_dir.join(format!("{}.old.{ts}.exe", id.as_str()));
            if target_path.exists() && fs::rename(&target_path, &retired).is_ok() {
                persist_err
                    .file
                    .persist(&target_path)
                    .map_err(|e| format!("热替换运行中的 {} 失败: {e}", id.title()))?;
            } else {
                return Err(format!(
                    "落盘 {} 至 {} 失败: {}",
                    id.title(),
                    target_path.display(),
                    persist_err.error
                ));
            }
        }
    }

    if id == ComponentId::Codex {
        if let Some(src_dir) = verified_source.parent() {
            for helper in ["codex-command-runner.exe", "codex-windows-sandbox-setup.exe"] {
                let helper_src = src_dir.join(helper);
                if helper_src.is_file() {
                    let helper_dst = bin_dir.join(helper);
                    if let Ok(mut helper_stage) = tempfile::NamedTempFile::new_in(bin_dir) {
                        if let Ok(mut hs) = fs::File::open(&helper_src) {
                            if io::copy(&mut hs, &mut helper_stage).is_ok() {
                                let _ = helper_stage.persist(&helper_dst);
                            }
                        }
                    }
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
}
