use std::path::Path;

const BLOCK_START: &str = "# >>> token-matrix setup >>>";
const BLOCK_END: &str = "# <<< token-matrix setup <<<";

/// 将受管 CLI 目录置顶注入用户持久 PATH，并同步更新当前进程环境。
pub fn ensure_user_path(bin_dir: &Path) -> Result<(), String> {
    prepend_current_process_path(bin_dir)?;

    #[cfg(windows)]
    {
        ensure_windows_user_path(bin_dir)?;
    }

    #[cfg(not(windows))]
    {
        ensure_unix_shell_profiles(bin_dir)?;
    }

    Ok(())
}

fn prepend_current_process_path(bin_dir: &Path) -> Result<(), String> {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir.to_path_buf()];
    for existing in std::env::split_paths(&current) {
        if existing != bin_dir {
            paths.push(existing);
        }
    }
    let joined = std::env::join_paths(paths).map_err(|e| format!("拼装进程 PATH 失败: {e}"))?;
    // SAFETY: 安装编排器在单门控协程内更新自身子进程继承环境。
    unsafe {
        std::env::set_var("PATH", joined);
    }
    Ok(())
}

/// 纯函数：合并 Windows 分号分隔 PATH，置顶受管目录并去重（大小写不敏感比较，保留原写法）。
pub fn merge_semicolon_path(existing: &str, target_dir: &str) -> String {
    let trimmed_target = target_dir.trim().trim_end_matches('\\');
    let mut parts = vec![target_dir.trim().to_owned()];
    for item in existing.split(';') {
        let clean = item.trim();
        if clean.is_empty() {
            continue;
        }
        if !clean
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(trimmed_target)
        {
            parts.push(clean.to_owned());
        }
    }
    parts.join(";")
}

#[cfg(windows)]
fn ensure_windows_user_path(bin_dir: &Path) -> Result<(), String> {
    use winreg::RegKey;
    use winreg::RegValue;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, RegType};

    let target = bin_dir
        .to_str()
        .ok_or_else(|| "受管目录包含无效 Unicode 字符".to_string())?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let env_key = hkcu
        .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
        .map_err(|e| format!("打开注册表 HKCU\\Environment 失败: {e}"))?;

    // 保留原注册表类型（通常为 REG_EXPAND_SZ），严禁一律降级为 REG_SZ 破坏 %USERPROFILE% 等变量。
    let (existing_str, value_type) = match env_key.get_raw_value("Path") {
        Ok(raw) => {
            let val: String = env_key.get_value("Path").unwrap_or_default();
            let ty = match raw.vtype {
                RegType::REG_SZ => RegType::REG_SZ,
                _ => RegType::REG_EXPAND_SZ,
            };
            (val, ty)
        }
        Err(_) => (String::new(), RegType::REG_EXPAND_SZ),
    };

    let merged = merge_semicolon_path(&existing_str, target);
    if merged != existing_str {
        let mut utf16: Vec<u16> = merged.encode_utf16().collect();
        utf16.push(0);
        let bytes: Vec<u8> = utf16.iter().flat_map(|u| u.to_le_bytes()).collect();
        let raw_val = RegValue {
            bytes,
            vtype: value_type,
        };
        env_key
            .set_raw_value("Path", &raw_val)
            .map_err(|e| format!("写入注册表 HKCU\\Environment\\Path 失败: {e}"))?;
        broadcast_windows_env_change();
    }
    Ok(())
}

#[cfg(windows)]
fn broadcast_windows_env_change() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };
    let env_wide: Vec<u16> = "Environment\0".encode_utf16().collect();
    let mut _result: usize = 0;
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            env_wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            &mut _result,
        );
    }
}

pub fn upsert_posix_profile_block(existing: &str, bin_dir: &Path) -> String {
    let escaped = bin_dir.display().to_string().replace('"', "\\\"");
    let block = format!(
        "{BLOCK_START}\nexport PATH=\"{escaped}:$PATH\"\n{BLOCK_END}"
    );
    if let (Some(start), Some(end_rel)) = (existing.find(BLOCK_START), existing.find(BLOCK_END)) {
        if end_rel >= start {
            let end = end_rel + BLOCK_END.len();
            let mut updated = String::with_capacity(existing.len() + block.len());
            updated.push_str(&existing[..start]);
            updated.push_str(&block);
            updated.push_str(&existing[end..]);
            return updated;
        }
    }
    let mut out = existing.trim_end().to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&block);
    out.push('\n');
    out
}

#[cfg(not(windows))]
fn ensure_unix_shell_profiles(bin_dir: &Path) -> Result<(), String> {
    let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    for rel in [".zshrc", ".bashrc", ".profile"] {
        let path = home.join(rel);
        if path.exists() || rel == ".profile" || (cfg!(target_os = "macos") && rel == ".zshrc") {
            let current = std::fs::read_to_string(&path).unwrap_or_default();
            let next = upsert_posix_profile_block(&current, bin_dir);
            if next != current {
                std::fs::write(&path, next)
                    .map_err(|e| format!("更新 Shell 配置 {} 失败: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_path_merge_prepends_and_deduplicates_case_insensitively() {
        let old = r"C:\Windows\System32;c:\users\alice\appdata\local\tokenmatrix\bin\;C:\Git\cmd";
        let merged = merge_semicolon_path(old, r"C:\Users\Alice\AppData\Local\TokenMatrix\bin");
        assert_eq!(
            merged,
            r"C:\Users\Alice\AppData\Local\TokenMatrix\bin;C:\Windows\System32;C:\Git\cmd"
        );
    }

    #[test]
    fn posix_block_is_idempotent() {
        let p = Path::new("/Users/alice/.local/bin");
        let once = upsert_posix_profile_block("export FOO=1\n", p);
        let twice = upsert_posix_profile_block(&once, p);
        assert_eq!(once, twice);
        assert!(twice.contains("export FOO=1"));
    }
}
