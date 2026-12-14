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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallCliOutcome {
    pub removed_files: usize,
    pub remaining_managed_clis: bool,
}

pub fn companion_filenames(id: ComponentId) -> &'static [&'static str] {
    #[cfg(windows)]
    {
        match id {
            ComponentId::Codex => &[
                "codex-code-mode-host.exe",
                "codex-command-runner.exe",
                "codex-windows-sandbox-setup.exe",
            ],
            _ => &[],
        }
    }
    #[cfg(not(windows))]
    {
        match id {
            ComponentId::Codex => &["codex-code-mode-host"],
            _ => &[],
        }
    }
}

pub fn detect_managed_cli(id: ComponentId, bin_dir: &Path) -> Option<PathBuf> {
    if !id.is_cli() {
        return None;
    }
    let path = bin_dir.join(binary_filename(id));
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

pub fn is_cli_installed(id: ComponentId, bin_dir: &Path) -> bool {
    detect_managed_cli(id, bin_dir).is_some()
}

pub fn has_any_managed_cli(bin_dir: &Path) -> bool {
    [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy]
        .into_iter()
        .any(|id| is_cli_installed(id, bin_dir))
}

/// 从受管目录卸载指定 CLI 的主二进制、伴随运行库及历史 `.old.` 残留文件；
/// 若在 Windows 下已卸载全部受管 CLI 且目录为空，则一并清理空的 `TokenMatrix\bin` 目录。
pub fn uninstall_cli_binary(
    id: ComponentId,
    bin_dir: &Path,
) -> Result<UninstallCliOutcome, String> {
    if !id.is_cli() {
        return Err("仅支持卸载命令行工具（Codex CLI / Claude Code / Antigravity CLI）".into());
    }

    if let Ok(dir_meta) = fs::symlink_metadata(bin_dir) {
        if !bin_dir.is_dir() {
            let kind = if dir_meta.file_type().is_symlink() {
                "失效符号链接"
            } else {
                "普通文件而非目录"
            };
            return Err(format!(
                "受管安装目录 {} 状态异常（当前为{kind}，可能被手动移动、替换或软链失效）",
                bin_dir.display()
            ));
        }
    }

    let mut target_names: Vec<&str> = vec![binary_filename(id)];
    target_names.extend_from_slice(companion_filenames(id));

    let mut prefixes: Vec<String> = vec![id.as_str().to_owned()];
    for helper in companion_filenames(id) {
        prefixes.push(helper.trim_end_matches(".exe").to_owned());
    }

    let mut removed_files = 0usize;
    for fname in target_names {
        let path = bin_dir.join(fname);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_dir() {
                return Err(format!(
                    "卸载 {} 失败：目标路径 {} 为异常目录而非可执行文件（可能被手动调整目录结构）",
                    id.title(),
                    path.display()
                ));
            }
            fs::remove_file(&path).map_err(|e| {
                if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied {
                    format!(
                        "无法删除正在运行的 {}（{}），请先关闭使用该工具的终端或 Orca 后重试卸载",
                        id.title(),
                        fname
                    )
                } else {
                    format!("删除 {} 文件 {} 失败: {e}", id.title(), path.display())
                }
            })?;
            removed_files += 1;
        }
    }

    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            let is_retired_for_id = prefixes
                .iter()
                .any(|p| s.starts_with(&format!("{p}.old.")));
            if is_retired_for_id {
                let p = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if !meta.file_type().is_dir() && fs::remove_file(&p).is_ok() {
                        removed_files += 1;
                    }
                }
            }
        }
    }

    let remaining_managed_clis = has_any_managed_cli(bin_dir);

    #[cfg(windows)]
    if !remaining_managed_clis {
        let _ = fs::remove_dir(bin_dir);
        if let Some(parent) = bin_dir.parent() {
            if parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("TokenMatrix"))
            {
                let _ = fs::remove_dir(parent);
            }
        }
    }

    Ok(UninstallCliOutcome {
        removed_files,
        remaining_managed_clis,
    })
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

    #[test]
    fn uninstalls_only_target_cli_and_companions_leaving_other_clis_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let codex_bin = bin_dir.join(binary_filename(ComponentId::Codex));
        let claude_bin = bin_dir.join(binary_filename(ComponentId::Claude));
        fs::write(&codex_bin, b"codex").unwrap();
        fs::write(&claude_bin, b"claude").unwrap();
        for helper in companion_filenames(ComponentId::Codex) {
            fs::write(bin_dir.join(helper), b"helper").unwrap();
        }
        fs::write(bin_dir.join("codex.old.12345.exe"), b"old").unwrap();

        assert!(is_cli_installed(ComponentId::Codex, &bin_dir));
        assert!(is_cli_installed(ComponentId::Claude, &bin_dir));

        let out1 = uninstall_cli_binary(ComponentId::Codex, &bin_dir).unwrap();
        assert!(out1.removed_files >= 2);
        assert!(out1.remaining_managed_clis);
        assert!(!codex_bin.exists());
        for helper in companion_filenames(ComponentId::Codex) {
            assert!(!bin_dir.join(helper).exists());
        }
        assert!(!bin_dir.join("codex.old.12345.exe").exists());
        assert!(claude_bin.is_file());

        let out2 = uninstall_cli_binary(ComponentId::Claude, &bin_dir).unwrap();
        assert_eq!(out2.removed_files, 1);
        assert!(!out2.remaining_managed_clis);
        assert!(!claude_bin.exists());

        assert!(uninstall_cli_binary(ComponentId::Orca, &bin_dir).is_err());
        assert!(uninstall_cli_binary(ComponentId::Ccswitch, &bin_dir).is_err());
    }

    #[test]
    fn uninstall_cli_binary_flags_directory_anomalies_for_ai_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        // 用户将 codex 路径替换成子目录时，必须明确报错以触发 AI 兜底，不能静默假成功
        let anomalous_dir = bin_dir.join(binary_filename(ComponentId::Codex));
        fs::create_dir_all(&anomalous_dir).unwrap();
        let err = uninstall_cli_binary(ComponentId::Codex, &bin_dir).unwrap_err();
        assert!(err.contains("异常目录"), "unexpected err: {err}");

        // 受管目录本身被替换成普通文件时，必须明确报错以触发 AI 兜底
        let fake_bin_dir = tmp.path().join("bin-as-file");
        fs::write(&fake_bin_dir, b"not-a-dir").unwrap();
        let err2 = uninstall_cli_binary(ComponentId::Codex, &fake_bin_dir).unwrap_err();
        assert!(err2.contains("状态异常"), "unexpected err: {err2}");
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_cli_binary_cleans_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let dangling = bin_dir.join(binary_filename(ComponentId::Codex));
        symlink(tmp.path().join("nonexistent-target"), &dangling).unwrap();
        assert!(fs::symlink_metadata(&dangling).is_ok());

        let out = uninstall_cli_binary(ComponentId::Codex, &bin_dir).unwrap();
        assert_eq!(out.removed_files, 1);
        assert!(fs::symlink_metadata(&dangling).is_err());
    }
}

