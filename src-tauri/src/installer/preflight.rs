use crate::bundle::{host_target, OfflineBundle};
use crate::installer::env as setup_env;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn verify_host_compatibility(bundle: &OfflineBundle) -> Result<(), String> {
    let current = host_target();
    if bundle.manifest.target != current {
        return Err(format!(
            "当前系统架构为 {current}，但打开的离线安装包面向 {}，请下载对应架构安装包",
            bundle.manifest.target
        ));
    }
    Ok(())
}

/// 标准用户级 CLI 目录（跨平台对齐官方原生安装器规范）：
/// - Windows / macOS / Linux 均使用 `~/.local/bin`（Claude Code、Antigravity CLI、macOS/Linux Codex 入口）
pub fn user_local_bin_dir(home: &Path) -> PathBuf {
    home.join(".local").join("bin")
}

/// OpenAI Codex 官方 Standalone 根目录：`$CODEX_HOME/packages/standalone`（默认 `~/.codex/packages/standalone`）。
pub fn codex_standalone_root(home: &Path) -> PathBuf {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    codex_home.join("packages").join("standalone")
}

/// OpenAI Codex 官方可见命令目录：
/// - Windows: `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`
/// - macOS / Linux: `~/.local/bin`
pub fn codex_visible_bin_dir(home: &Path, local_app_data: Option<&Path>) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = local_app_data {
            return base.join("Programs").join("OpenAI").join("Codex").join("bin");
        }
        return home
            .join("AppData")
            .join("Local")
            .join("Programs")
            .join("OpenAI")
            .join("Codex")
            .join("bin");
    }
    #[cfg(not(windows))]
    {
        let _ = local_app_data;
        user_local_bin_dir(home)
    }
}

/// Anthropic Claude Code 官方原生版本目录：`~/.local/share/claude/versions`。
pub fn claude_versions_dir(home: &Path) -> PathBuf {
    home.join(".local")
        .join("share")
        .join("claude")
        .join("versions")
}

/// xAI Grok Build 官方标准可见命令目录（对齐 `https://x.ai/cli/install.sh` 与 `install.ps1`）：
/// - macOS / Linux：`~/.grok/bin`
/// - Windows：`%USERPROFILE%\.grok\bin`
pub fn grok_bin_dir(home: &Path) -> PathBuf {
    home.join(".grok").join("bin")
}

/// 获取默认用户级标准 CLI 主目录（`~/.local/bin`）。
pub fn managed_bin_dir() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    Ok(user_local_bin_dir(&home))
}

/// 返回需要注入到用户 PATH 的全部官方标准 CLI 目录（按优先级排序）：
/// - Windows: `[%LOCALAPPDATA%\Programs\OpenAI\Codex\bin, %USERPROFILE%\.local\bin, %USERPROFILE%\.grok\bin]`
/// - macOS / Linux: `[~/.local/bin, ~/.grok/bin]`
pub fn official_cli_path_dirs(home: &Path, local_app_data: Option<&Path>) -> Vec<PathBuf> {
    let local_bin = user_local_bin_dir(home);
    let codex_bin = codex_visible_bin_dir(home, local_app_data);
    let grok_bin = grok_bin_dir(home);
    let mut dirs_out = Vec::with_capacity(3);
    for dir in [codex_bin, local_bin, grok_bin] {
        if !dirs_out.iter().any(|existing| existing == &dir) {
            dirs_out.push(dir);
        }
    }
    dirs_out
}

/// 旧版 v0.1~v0.4.2 私有隔离目录（仅 Windows 使用过 `%LOCALAPPDATA%\TokenMatrix\bin`）。
pub fn legacy_windows_bin_dir(local_app_data: Option<&Path>) -> Option<PathBuf> {
    local_app_data.map(|base| base.join("TokenMatrix").join("bin"))
}

/// 预创建标准用户级 CLI 目录，并清理历史热替换遗留的 `.old.` 临时文件。
pub fn prepare_managed_bin_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("无法创建标准工具目录 {}: {e}", dir.display()))?;
    cleanup_old_retired_files(dir);
    Ok(())
}

fn cleanup_old_retired_files(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.contains(".old.") || s.contains(".retired.") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationReport {
    pub detected: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleaned_paths: Vec<String>,
    pub outcome: String,
}

/// 自动检测并无感迁移旧版（v0.1 ~ v0.4.2）私有单二进制残留：
/// - Windows：清理 `%LOCALAPPDATA%\TokenMatrix\bin` 下的单文件二进制，并从 HKCU Path 移除旧目录（防止遮蔽官方标准版）；
/// - macOS / Linux：清理 `~/.local/bin` 下旧版残缺的普通文件 `codex` / `codex-code-mode-host` 与 `.old.` 残留（若 `codex` 是非官方完整包的单文件，标记迁移并由后续官方 Standalone 软链原子替换）。
pub fn migrate_legacy_installations(
    home: &Path,
    local_app_data: Option<&Path>,
    clean_windows_registry: bool,
) -> LegacyMigrationReport {
    let mut detected = false;
    let mut cleaned_paths: Vec<String> = Vec::new();
    let mut had_locked_failure = false;

    // 1. Windows 旧版 `%LOCALAPPDATA%\TokenMatrix\bin` 清理与 PATH 注销
    if let Some(legacy_dir) = legacy_windows_bin_dir(local_app_data) {
        if legacy_dir.is_dir() {
            let legacy_names = [
                "codex.exe",
                "codex-code-mode-host.exe",
                "codex-command-runner.exe",
                "codex-windows-sandbox-setup.exe",
                "claude.exe",
                "agy.exe",
            ];
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();

            if let Ok(entries) = fs::read_dir(&legacy_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let fname = entry.file_name();
                    let fname_str = fname.to_string_lossy();
                    let lower = fname_str.to_ascii_lowercase();
                    let is_legacy_file = legacy_names.iter().any(|n| *n == lower)
                        || lower.contains(".old.")
                        || lower.contains(".retired.");
                    if !is_legacy_file {
                        continue;
                    }
                    detected = true;
                    match fs::remove_file(&path) {
                        Ok(()) => cleaned_paths.push(path.display().to_string()),
                        Err(_) => {
                            // Windows 上若旧进程正在占用文件，重命名为不匹配命令名的 `.retired.<ts>`，立即解除 PATH 遮蔽
                            let retired = legacy_dir.join(format!("{fname_str}.retired.{ts}"));
                            if fs::rename(&path, &retired).is_ok() {
                                cleaned_paths.push(format!("{} (已移出)", path.display()));
                            } else {
                                had_locked_failure = true;
                            }
                        }
                    }
                }
            }

            if clean_windows_registry {
                if setup_env::remove_user_path_entry(&legacy_dir).is_ok() && detected {
                    cleaned_paths.push(format!("HKCU\\Path:{}", legacy_dir.display()));
                }
            }

            // 尝试移除空的旧目录（若仍有用户自定义文件则自然保留不强删）
            if fs::remove_dir(&legacy_dir).is_ok() {
                if let Some(parent) = legacy_dir.parent() {
                    if parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("TokenMatrix"))
                    {
                        let _ = fs::remove_dir(parent);
                    }
                }
            }
        }
    }

    // 2. Unix 旧版 `~/.local/bin` 裸单文件 Codex 残缺副本检测与清理
    let local_bin = user_local_bin_dir(home);
    if local_bin.is_dir() {
        cleanup_old_retired_files(&local_bin);

        #[cfg(not(windows))]
        {
            let codex_entry = local_bin.join("codex");
            if let Ok(meta) = fs::symlink_metadata(&codex_entry) {
                if meta.file_type().is_file() && !local_bin.join("codex-package.json").is_file() {
                    // 旧版直接把单个裸 codex 拷贝到 ~/.local/bin/codex（缺少 codex-package.json），移除让官方完整包软链接管
                    detected = true;
                    match fs::remove_file(&codex_entry) {
                        Ok(()) => cleaned_paths.push(codex_entry.display().to_string()),
                        Err(_) => had_locked_failure = true,
                    }
                }
            }
            let host_entry = local_bin.join("codex-code-mode-host");
            if let Ok(meta) = fs::symlink_metadata(&host_entry) {
                if meta.file_type().is_file() {
                    detected = true;
                    if fs::remove_file(&host_entry).is_ok() {
                        cleaned_paths.push(host_entry.display().to_string());
                    }
                }
            }
        }
    }

    let outcome = if !detected {
        "none"
    } else if had_locked_failure && cleaned_paths.is_empty() {
        "failed"
    } else if had_locked_failure {
        "partial"
    } else {
        "migrated"
    };

    LegacyMigrationReport {
        detected,
        cleaned_paths,
        outcome: outcome.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_windows_tokenmatrix_bin_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let local_app_data = tmp.path().join("AppDataLocal");
        let legacy_bin = local_app_data.join("TokenMatrix").join("bin");
        fs::create_dir_all(&legacy_bin).unwrap();
        fs::write(legacy_bin.join("codex.exe"), b"old-codex").unwrap();
        fs::write(legacy_bin.join("codex-code-mode-host.exe"), b"old-host").unwrap();
        fs::write(legacy_bin.join("claude.exe"), b"old-claude").unwrap();

        let report = migrate_legacy_installations(&home, Some(&local_app_data), false);
        assert!(report.detected);
        assert_eq!(report.outcome, "migrated");
        assert!(report.cleaned_paths.len() >= 3);
        assert!(!legacy_bin.join("codex.exe").exists());
        assert!(!legacy_bin.exists());
    }

    #[cfg(not(windows))]
    #[test]
    fn migrates_legacy_unix_bare_codex_binary_without_touching_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        fs::write(local_bin.join("codex"), b"bare-codex").unwrap();
        fs::write(local_bin.join("codex-code-mode-host"), b"bare-host").unwrap();

        let report = migrate_legacy_installations(home, None, false);
        assert!(report.detected);
        assert_eq!(report.outcome, "migrated");
        assert!(!local_bin.join("codex").exists());
        assert!(!local_bin.join("codex-code-mode-host").exists());
    }
}
