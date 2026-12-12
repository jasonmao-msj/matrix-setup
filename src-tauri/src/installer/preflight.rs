use crate::bundle::{OfflineBundle, host_target};
use std::fs;
use std::path::{Path, PathBuf};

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

/// 获取用户级免提权受管 CLI 目录：
/// - Windows: `%LOCALAPPDATA%\TokenMatrix\bin`
/// - macOS / Linux: `~/.local/bin`
pub fn managed_bin_dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let base = dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .ok_or_else(|| "无法定位 Windows 用户本地应用目录 (%LOCALAPPDATA%)".to_string())?;
        return Ok(base.join("TokenMatrix").join("bin"));
    }
    #[cfg(not(windows))]
    {
        let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
        Ok(home.join(".local").join("bin"))
    }
}

/// 预创建受管目录，并顺手清理上一次运行中热替换遗留的 `.old.` 历史可执行文件。
pub fn prepare_managed_bin_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("无法创建受管工具目录 {}: {e}", dir.display()))?;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().contains(".old.") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}
