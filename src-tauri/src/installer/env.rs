use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const BLOCK_START: &str = "# >>> token-matrix setup >>>";
const BLOCK_END: &str = "# <<< token-matrix setup <<<";

/// 将一个或多个官方标准 CLI 目录按顺序置顶注入用户持久 PATH，并同步更新当前进程及桌面会话环境。
pub fn ensure_user_paths(bin_dirs: &[PathBuf]) -> Result<(), String> {
    if bin_dirs.is_empty() {
        return Ok(());
    }
    // 反向置顶使 bin_dirs[0] 最终位于当前进程与 Windows 注册表 PATH 最前面
    for dir in bin_dirs.iter().rev() {
        prepend_current_process_path(dir)?;
        #[cfg(windows)]
        {
            ensure_windows_user_path(dir)?;
        }
    }
    // Unix Shell Profile 仅维护单个 `# >>> token-matrix setup >>>` 区块，须一次性写入全部目录以防相互覆盖
    #[cfg(not(windows))]
    {
        ensure_unix_shell_profiles_for_dirs(bin_dirs)?;
    }

    #[cfg(target_os = "macos")]
    if let Ok(fresh) = build_desktop_launch_path(&bin_dirs[0], &bin_dirs[1..]) {
        sync_macos_launchctl_path(&fresh);
    }

    Ok(())
}

/// 将单个标准 CLI 目录置顶注入用户持久 PATH。
pub fn ensure_user_path(bin_dir: &Path) -> Result<(), String> {
    ensure_user_paths(&[bin_dir.to_path_buf()])
}

/// 从 Windows HKCU 用户 PATH 中安全移除单个历史旧目录（例如旧版 `%LOCALAPPDATA%\TokenMatrix\bin`）。
pub fn remove_user_path_entry(target_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        remove_windows_user_path(target_dir)?;
    }
    #[cfg(not(windows))]
    {
        let _ = target_dir;
    }
    Ok(())
}

/// 模拟 Orca 新开登录终端的真实 PATH 顺序，解析用户敲下 `<binary_name>` 时第一顺位真正命中的绝对路径：
/// - Windows：按系统真实解析顺序（HKLM 系统 Path 优先于 HKCU 用户 Path）展开 `%VAR%` 并按 `.exe / .cmd / .bat` 查找；
/// - macOS / Linux：使用用户登录交互式 Shell（`zsh -lic` / `bash -lic`）以干净环境执行 `command -v`，捕获 `.zprofile` / `.zshrc` / `oh-my-zsh` / `nvm` 真实 PATH 顺序。
pub fn resolve_first_in_user_shell(binary_name: &str, home_dir: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let _ = home_dir;
        let dirs = read_windows_registry_paths_system_first();
        let search_dirs = if dirs.is_empty() {
            std::env::var_os("PATH")
                .map(|raw| std::env::split_paths(&raw).collect::<Vec<_>>())
                .unwrap_or_default()
        } else {
            dirs
        };
        for dir in search_dirs {
            for ext in [".exe", ".cmd", ".bat", ""] {
                let cand = dir.join(format!("{binary_name}{ext}"));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
            .unwrap_or_else(|| {
                if cfg!(target_os = "macos") && Path::new("/bin/zsh").is_file() {
                    "/bin/zsh".to_owned()
                } else if Path::new("/bin/bash").is_file() {
                    "/bin/bash".to_owned()
                } else {
                    "/bin/sh".to_owned()
                }
            });
        let is_fish = Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("fish"));
        // 以最小化基础 PATH 启动登录交互式 Shell，忠实还原用户新开 Orca 终端时的真实解析结果
        let output = if is_fish {
            let script = format!("command -v {binary_name} 2>/dev/null");
            std::process::Command::new(&shell)
                .args(["-l", "-c", &script])
                .env("HOME", home_dir)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .stdin(std::process::Stdio::null())
                .output()
                .ok()?
        } else {
            let script = format!("command -v -- {binary_name} 2>/dev/null");
            std::process::Command::new(&shell)
                .args(["-lic", &script])
                .env("HOME", home_dir)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .stdin(std::process::Stdio::null())
                .output()
                .ok()?
        };
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines().rev() {
            let trimmed = line.trim();
            if trimmed.starts_with('/') && Path::new(trimmed).is_file() {
                return Some(PathBuf::from(trimmed));
            }
        }
        None
    }
}

/// 构造启动桌面工作台（尤其是 Orca 与 CC Switch）时的最新完整 `PATH`：
/// 1. 受管 `bin_dir` 与所有新装 CLI 父目录最高优先级置顶；
/// 2. Windows 下实时读取并展开 `HKCU` + `HKLM` 注册表持久 `Path`，消除旧父进程（如浏览器/旧 Explorer）缓存的陈旧环境；
/// 3. 与当前进程继承的 `PATH` 大小写不敏感去重合并，确保 Orca 启动瞬间即可发现 `codex` / `claude` / `agy`。
pub fn build_desktop_launch_path(
    bin_dir: &Path,
    extra_cli_dirs: &[PathBuf],
) -> Result<OsString, String> {
    let mut priority = vec![bin_dir.to_path_buf()];
    for dir in extra_cli_dirs {
        priority.push(dir.clone());
    }

    #[cfg(windows)]
    {
        if bin_dir.is_dir() {
            let _ = ensure_windows_user_path(bin_dir);
        }
        let reg_dirs = read_windows_registry_paths();
        return compose_launch_path(
            &priority,
            &reg_dirs,
            std::env::var_os("PATH").as_deref(),
            true,
        );
    }

    #[cfg(not(windows))]
    {
        let mut standard = Vec::new();
        if let Some(home) = dirs::home_dir() {
            standard.push(home.join(".local/bin"));
            standard.push(home.join(".grok/bin"));
        }
        for sys in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let p = PathBuf::from(sys);
            if p.is_dir() {
                standard.push(p);
            }
        }
        let joined = compose_launch_path(
            &priority,
            &standard,
            std::env::var_os("PATH").as_deref(),
            false,
        )?;
        #[cfg(target_os = "macos")]
        sync_macos_launchctl_path(&joined);
        Ok(joined)
    }
}

/// 纯函数：按优先级合并并去重多路 `PATH` 目录列表。
pub fn compose_launch_path(
    priority_dirs: &[PathBuf],
    supplemental_dirs: &[PathBuf],
    inherited_path: Option<&OsStr>,
    case_insensitive: bool,
) -> Result<OsString, String> {
    let mut merged: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    let mut push_unique = |p: PathBuf| {
        let raw = p.to_string_lossy();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = if case_insensitive {
            trimmed
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase()
        } else {
            trimmed.trim_end_matches('/').to_owned()
        };
        if !key.is_empty() && !seen.contains(&key) {
            seen.push(key);
            merged.push(PathBuf::from(trimmed));
        }
    };

    for d in priority_dirs {
        push_unique(d.clone());
    }
    for d in supplemental_dirs {
        push_unique(d.clone());
    }
    if let Some(raw_env) = inherited_path {
        for d in std::env::split_paths(raw_env) {
            push_unique(d);
        }
    }

    std::env::join_paths(merged).map_err(|e| format!("拼装桌面启动 PATH 失败: {e}"))
}

/// 纯函数：展开 Windows `REG_EXPAND_SZ` 路径中的 `%VAR%` 占位符。
pub fn expand_windows_vars_with<F>(input: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_first = &rest[start + 1..];
        if let Some(end) = after_first.find('%') {
            let var_name = &after_first[..end];
            if !var_name.is_empty()
                && var_name.len() <= 128
                && !var_name.contains(['\\', '/', ' '])
            {
                if let Some(resolved) = lookup(var_name) {
                    out.push_str(&resolved);
                } else {
                    out.push('%');
                    out.push_str(var_name);
                    out.push('%');
                }
                rest = &after_first[end + 1..];
                continue;
            }
        }
        out.push('%');
        rest = after_first;
    }
    out.push_str(rest);
    out
}

fn prepend_current_process_path(bin_dir: &Path) -> Result<(), String> {
    let joined = compose_launch_path(
        &[bin_dir.to_path_buf()],
        &[],
        std::env::var_os("PATH").as_deref(),
        cfg!(windows),
    )?;
    // SAFETY: 安装编排器在单门控协程内更新自身子进程继承环境。
    unsafe {
        std::env::set_var("PATH", joined);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowedCli {
    pub binary_name: String,
    pub shadowing_path: PathBuf,
}

/// 纯函数：检测给定 `search_dirs` 中排在 `managed_dir` 之前、存在同名可执行文件的阴影旧版 CLI。
pub fn detect_shadowed_clis_in_dirs(
    managed_dir: &Path,
    search_dirs: &[PathBuf],
    binary_names: &[&str],
    case_insensitive: bool,
) -> Vec<ShadowedCli> {
    let norm = |p: &Path| -> String {
        let s = p.to_string_lossy().trim().to_owned();
        if case_insensitive {
            s.trim_end_matches(['\\', '/']).to_ascii_lowercase()
        } else {
            s.trim_end_matches('/').to_owned()
        }
    };
    let managed_key = norm(managed_dir);
    let mut found = Vec::new();

    for dir in search_dirs {
        let key = norm(dir);
        if key.is_empty() {
            continue;
        }
        if key == managed_key {
            // 已经到达受管目录，其后的目录不会遮蔽受管目录
            break;
        }
        for &base in binary_names {
            let candidates: Vec<String> = if case_insensitive {
                vec![
                    format!("{base}.exe"),
                    format!("{base}.cmd"),
                    format!("{base}.bat"),
                    base.to_owned(),
                ]
            } else {
                vec![base.to_owned()]
            };
            for fname in candidates {
                let p = dir.join(&fname);
                if p.is_file() {
                    // 若前置目录中的符号链接指向受管目录内的同一个物理目标（例如 ~/.local/bin/grok -> ~/.grok/bin/grok），不算遮蔽
                    let expected_target = managed_dir.join(&fname);
                    if expected_target.is_file() {
                        let canon_p = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                        let canon_exp = std::fs::canonicalize(&expected_target)
                            .unwrap_or_else(|_| expected_target.clone());
                        let same_file = if case_insensitive {
                            canon_p
                                .to_string_lossy()
                                .eq_ignore_ascii_case(&canon_exp.to_string_lossy())
                        } else {
                            canon_p == canon_exp
                        };
                        if same_file {
                            break;
                        }
                    }
                    found.push(ShadowedCli {
                        binary_name: base.to_owned(),
                        shadowing_path: p,
                    });
                    break;
                }
            }
        }
    }
    found
}

/// 纯函数：按每个 CLI 各自期望的官方目录检测排在其之前的阴影旧版 CLI，
/// 避免 Windows 上将 Codex 自己的官方目录 `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin` 误报为遮蔽 `~/.local/bin` 的旧版。
pub fn detect_shadowed_clis_by_expected_dir(
    targets: &[(&str, &Path)],
    search_dirs: &[PathBuf],
    case_insensitive: bool,
) -> Vec<ShadowedCli> {
    let mut found = Vec::new();
    for &(binary_name, expected_dir) in targets {
        let mut hits = detect_shadowed_clis_in_dirs(
            expected_dir,
            search_dirs,
            &[binary_name],
            case_insensitive,
        );
        found.append(&mut hits);
    }
    found
}

/// 扫描当前系统 PATH（Windows 下含 HKLM 系统 PATH 在前的真实解析顺序），
/// 按每个 CLI 各自的官方标准目录检测可能遮蔽它们的外部旧版 CLI。
pub fn detect_shadowed_cli_binaries(bin_dir: &Path) -> Vec<ShadowedCli> {
    #[cfg(windows)]
    let search_dirs = {
        // Windows 真实解析顺序：系统 HKLM Path 在前，用户 HKCU Path 在后
        let mut dirs = read_windows_registry_paths_system_first();
        if dirs.is_empty() {
            if let Some(raw) = std::env::var_os("PATH") {
                dirs = std::env::split_paths(&raw).collect();
            }
        }
        dirs
    };
    #[cfg(not(windows))]
    let search_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();

    let codex_expected_dir = dirs::home_dir()
        .map(|h| {
            let local_app = dirs::data_local_dir();
            crate::installer::preflight::codex_visible_bin_dir(&h, local_app.as_deref())
        })
        .unwrap_or_else(|| bin_dir.to_path_buf());
    let grok_expected_dir = dirs::home_dir()
        .map(|h| crate::installer::preflight::grok_bin_dir(&h))
        .unwrap_or_else(|| bin_dir.to_path_buf());

    detect_shadowed_clis_by_expected_dir(
        &[
            ("codex", codex_expected_dir.as_path()),
            ("claude", bin_dir),
            ("agy", bin_dir),
            ("grok", grok_expected_dir.as_path()),
        ],
        &search_dirs,
        cfg!(windows),
    )
}

#[cfg(windows)]
fn read_windows_registry_paths_system_first() -> Vec<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};

    let env_snapshot: Vec<(String, String)> = std::env::vars().collect();
    let lookup = |name: &str| -> Option<String> {
        env_snapshot
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let mut dirs = Vec::new();
    for (hkey, subkey) in [
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
        (HKEY_CURRENT_USER, "Environment"),
    ] {
        if let Ok(key) = RegKey::predef(hkey).open_subkey_with_flags(subkey, KEY_READ) {
            let raw: String = key
                .get_value("Path")
                .or_else(|_| key.get_value("PATH"))
                .unwrap_or_default();
            if !raw.trim().is_empty() {
                let expanded = expand_windows_vars_with(&raw, lookup);
                for part in expanded.split(';') {
                    let clean = part.trim().trim_matches('"');
                    if !clean.is_empty() {
                        dirs.push(PathBuf::from(clean));
                    }
                }
            }
        }
    }
    dirs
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

/// 纯函数：从 Windows 分号分隔 PATH 中移除指定目录（大小写与尾部斜杠不敏感，保留其余条目原写法）。
pub fn remove_semicolon_path(existing: &str, target_dir: &str) -> String {
    let trimmed_target = target_dir.trim().trim_end_matches(['\\', '/']);
    let mut parts = Vec::new();
    for item in existing.split(';') {
        let clean = item.trim();
        if clean.is_empty() {
            continue;
        }
        if !clean
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(trimmed_target)
        {
            parts.push(clean.to_owned());
        }
    }
    parts.join(";")
}

/// 当所有受管 CLI 均已卸载时，从用户持久 PATH 中移除安装器注入的受管目录条目。
pub fn remove_user_path(bin_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        remove_windows_user_path(bin_dir)?;
    }

    #[cfg(not(windows))]
    {
        let _ = bin_dir;
        remove_unix_shell_profiles()?;
    }

    Ok(())
}

#[cfg(windows)]
fn read_windows_registry_paths() -> Vec<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};

    let env_snapshot: Vec<(String, String)> = std::env::vars().collect();
    let lookup = |name: &str| -> Option<String> {
        env_snapshot
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };

    let mut dirs = Vec::new();
    let sources = [
        (HKEY_CURRENT_USER, "Environment"),
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ];

    for (hkey, subkey) in sources {
        if let Ok(key) = RegKey::predef(hkey).open_subkey_with_flags(subkey, KEY_READ) {
            let raw: String = key
                .get_value("Path")
                .or_else(|_| key.get_value("PATH"))
                .unwrap_or_default();
            if !raw.trim().is_empty() {
                let expanded = expand_windows_vars_with(&raw, lookup);
                for part in expanded.split(';') {
                    let clean = part.trim().trim_matches('"');
                    if !clean.is_empty() {
                        dirs.push(PathBuf::from(clean));
                    }
                }
            }
        }
    }
    dirs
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
fn remove_windows_user_path(bin_dir: &Path) -> Result<(), String> {
    use winreg::RegKey;
    use winreg::RegValue;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, RegType};

    let target = bin_dir
        .to_str()
        .ok_or_else(|| "受管目录包含无效 Unicode 字符".to_string())?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(env_key) = hkcu.open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE) else {
        return Ok(());
    };

    let Ok(raw) = env_key.get_raw_value("Path") else {
        return Ok(());
    };
    let existing_str: String = env_key.get_value("Path").unwrap_or_default();
    let value_type = match raw.vtype {
        RegType::REG_SZ => RegType::REG_SZ,
        _ => RegType::REG_EXPAND_SZ,
    };

    let updated = remove_semicolon_path(&existing_str, target);
    if updated != existing_str {
        let mut utf16: Vec<u16> = updated.encode_utf16().collect();
        utf16.push(0);
        let bytes: Vec<u8> = utf16.iter().flat_map(|u| u.to_le_bytes()).collect();
        let raw_val = RegValue {
            bytes,
            vtype: value_type,
        };
        env_key
            .set_raw_value("Path", &raw_val)
            .map_err(|e| format!("清理注册表 HKCU\\Environment\\Path 失败: {e}"))?;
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

#[cfg(target_os = "macos")]
fn sync_macos_launchctl_path(joined_path: &OsStr) {
    if let Some(s) = joined_path.to_str() {
        let _ = std::process::Command::new("/bin/launchctl")
            .args(["setenv", "PATH", s])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

pub fn upsert_posix_profile_block(existing: &str, bin_dir: &Path) -> String {
    upsert_posix_profile_block_dirs(existing, &[bin_dir.to_path_buf()])
}

pub fn upsert_posix_profile_block_dirs(existing: &str, bin_dirs: &[PathBuf]) -> String {
    let mut unique: Vec<String> = Vec::new();
    for dir in bin_dirs {
        let escaped = dir.display().to_string().replace('"', "\\\"");
        if !escaped.is_empty() && !unique.contains(&escaped) {
            unique.push(escaped);
        }
    }
    if unique.is_empty() {
        return existing.to_owned();
    }
    let joined = unique.join(":");
    let block = format!("{BLOCK_START}\nexport PATH=\"{joined}:$PATH\"\n{BLOCK_END}");
    // 总是先移除旧区块再追加至文件末尾：
    // 若用户后来在 `.zprofile`/`.zshrc` 末尾添加了 `eval "$(/opt/homebrew/bin/brew shellenv)"` 或 `nvm`/`oh-my-zsh`，
    // 原地替换会导致 `~/.local/bin` 与 `~/.grok/bin` 永久被 Homebrew/nvm 反超遮蔽；置尾可确保官方受管目录始终压顶且无需 sudo。
    let cleaned = remove_posix_profile_block(existing);
    let mut out = cleaned.trim_end().to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&block);
    out.push('\n');
    out
}

/// 纯函数：从 Shell 配置文件内容中移除安装器写入的受管 PATH 区块，其余内容原样保留。
pub fn remove_posix_profile_block(existing: &str) -> String {
    let (Some(start), Some(end_rel)) = (existing.find(BLOCK_START), existing.find(BLOCK_END)) else {
        return existing.to_owned();
    };
    if end_rel < start {
        return existing.to_owned();
    }
    let end = end_rel + BLOCK_END.len();
    let before = existing[..start].trim_end_matches(['\r', '\n']);
    let after = existing[end..].trim_start_matches(['\r', '\n']);

    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{before}\n"),
        (true, false) => format!("{after}\n").trim_end_matches("\n\n").to_owned() + "\n",
        (false, false) => format!("{before}\n\n{after}"),
    }
}

#[cfg(not(windows))]
fn remove_unix_shell_profiles() -> Result<(), String> {
    let Some(home) = dirs::home_dir() else {
        return Ok(());
    };
    let opts = super::fs_ops::WriteOptions::preserve_or_default_with_readonly_backup(
        0o644,
        ".tm-orig",
    );
    for rel in [".zprofile", ".zshrc", ".bash_profile", ".bashrc", ".profile"] {
        let path = home.join(rel);
        if path.is_file() {
            let current = std::fs::read_to_string(&path).unwrap_or_default();
            let next = remove_posix_profile_block(&current);
            if next != current {
                // 卸载清理阶段若个别历史辅助 Shell 文件受只读外部卷限制，记录忽略而不阻塞清理
                let _ = super::fs_ops::atomic_write_bytes(&path, next.as_bytes(), opts);
            }
        }
    }
    let fish_snippet = home.join(".config/fish/conf.d/token-matrix.fish");
    if fish_snippet.is_file() {
        let _ = std::fs::remove_file(fish_snippet);
    }
    Ok(())
}

#[cfg(not(windows))]
fn primary_shell_profiles_for_login(login_shell: Option<&str>) -> &'static [&'static str] {
    let shell_lower = login_shell.unwrap_or_default().to_ascii_lowercase();
    if shell_lower.contains("bash") {
        &[".bash_profile", ".bashrc", ".profile"]
    } else if shell_lower.contains("zsh") || cfg!(target_os = "macos") {
        &[".zprofile", ".zshrc"]
    } else if shell_lower.contains("fish") {
        &[".profile"]
    } else {
        &[".bashrc", ".profile"]
    }
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn ensure_unix_shell_profiles_in_home(
    home: &Path,
    bin_dir: &Path,
    login_shell: Option<&str>,
) -> Result<Vec<String>, String> {
    ensure_unix_shell_profiles_dirs_in_home(home, &[bin_dir.to_path_buf()], login_shell)
}

#[cfg(not(windows))]
fn ensure_unix_shell_profiles_dirs_in_home(
    home: &Path,
    bin_dirs: &[PathBuf],
    login_shell: Option<&str>,
) -> Result<Vec<String>, String> {
    let primary_set = primary_shell_profiles_for_login(login_shell);
    let shell_lower = login_shell.unwrap_or_default().to_ascii_lowercase();
    let is_bash_login = shell_lower.contains("bash")
        || (!cfg!(target_os = "macos") && shell_lower.is_empty());
    let is_zsh_login = shell_lower.contains("zsh") || cfg!(target_os = "macos");
    let is_fish_login = shell_lower.contains("fish");
    let opts = super::fs_ops::WriteOptions::preserve_or_default_with_readonly_backup(
        0o644,
        ".tm-orig",
    );
    let mut primary_ok = false;
    let mut primary_errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // macOS / Linux 登录及交互式 Shell（含 Orca 终端）全部经由 fs_ops 原子替换
    // （支持在父目录 ~ 可写时自动保留 .tm-orig 备份并替换 root-owned 只读文件，同时不斩断 dotfiles 软链）。
    for rel in [".zprofile", ".zshrc", ".bash_profile", ".bashrc", ".profile"] {
        let path = home.join(rel);
        let is_primary = primary_set.contains(&rel);
        let should_create = rel == ".profile"
            || (is_zsh_login && (rel == ".zprofile" || rel == ".zshrc"))
            || (is_bash_login && rel == ".bashrc");
        let exists = std::fs::symlink_metadata(&path).is_ok();
        if !exists && !should_create {
            continue;
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        let next = upsert_posix_profile_block_dirs(&current, bin_dirs);
        if next == current {
            if is_primary {
                primary_ok = true;
            }
            continue;
        }
        match super::fs_ops::atomic_write_bytes(&path, next.as_bytes(), opts) {
            Ok(()) => {
                if is_primary {
                    primary_ok = true;
                }
            }
            Err(e) => {
                let msg = format!("更新 Shell 配置 {} 失败: {e}", path.display());
                if is_primary {
                    primary_errors.push(msg);
                } else {
                    warnings.push(msg);
                }
            }
        }
    }

    // Linux/macOS fish 用户：若当前登录 Shell 为 fish 或 `~/.config/fish` 已存在，写入独立 conf.d 片段置顶全部官方目录
    let fish_dir = home.join(".config/fish");
    if is_fish_login || fish_dir.is_dir() {
        let conf_d = fish_dir.join("conf.d");
        let snippet_path = conf_d.join("token-matrix.fish");
        let mut fish_lines = vec![BLOCK_START.to_owned()];
        for dir in bin_dirs.iter().rev() {
            let escaped = dir
                .display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            fish_lines.push(format!("fish_add_path --prepend \"{escaped}\""));
        }
        fish_lines.push(BLOCK_END.to_owned());
        let content = format!("{}\n", fish_lines.join("\n"));
        match std::fs::create_dir_all(&conf_d)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                super::fs_ops::atomic_write_bytes(&snippet_path, content.as_bytes(), opts)
            }) {
            Ok(()) => {
                if is_fish_login {
                    primary_ok = true;
                }
            }
            Err(e) => {
                let msg = format!("更新 fish 配置 {} 失败: {e}", snippet_path.display());
                if is_fish_login {
                    primary_errors.push(msg);
                } else {
                    warnings.push(msg);
                }
            }
        }
    }

    if !primary_ok && !primary_errors.is_empty() {
        return Err(primary_errors.join("；"));
    }
    warnings.extend(primary_errors);
    Ok(warnings)
}

#[cfg(not(windows))]
fn ensure_unix_shell_profiles_for_dirs(bin_dirs: &[PathBuf]) -> Result<(), String> {
    let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    let login_shell = std::env::var("SHELL").ok();
    let _warnings =
        ensure_unix_shell_profiles_dirs_in_home(&home, bin_dirs, login_shell.as_deref())?;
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
    fn expands_windows_registry_percent_variables_and_preserves_unknowns() {
        let raw = r"%LOCALAPPDATA%\TokenMatrix\bin;%SystemRoot%\system32;%UNKNOWN_VAR%\tools";
        let expanded = expand_windows_vars_with(raw, |k| match k.to_ascii_lowercase().as_str() {
            "localappdata" => Some(r"C:\Users\Alice\AppData\Local".into()),
            "systemroot" => Some(r"C:\Windows".into()),
            _ => None,
        });
        assert_eq!(
            expanded,
            r"C:\Users\Alice\AppData\Local\TokenMatrix\bin;C:\Windows\system32;%UNKNOWN_VAR%\tools"
        );
    }

    #[test]
    fn compose_launch_path_puts_managed_cli_dir_first_and_deduplicates() {
        let priority = vec![PathBuf::from("/tmp/tm-bin")];
        let supp = vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/tmp/tm-bin/")];
        let inherited = std::env::join_paths(["/usr/bin", "/usr/local/bin"]).unwrap();
        let out = compose_launch_path(&priority, &supp, Some(&inherited), false).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&out).collect();
        assert_eq!(
            parts,
            vec![
                PathBuf::from("/tmp/tm-bin"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
            ]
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

    #[test]
    fn posix_block_moves_to_end_after_brew_shellenv() {
        let p = Path::new("/Users/alice/.local/bin");
        let stale = format!(
            "{BLOCK_START}\nexport PATH=\"/Users/alice/.local/bin:$PATH\"\n{BLOCK_END}\n\neval \"$(/opt/homebrew/bin/brew shellenv)\"\n"
        );
        let updated = upsert_posix_profile_block(&stale, p);
        let brew_pos = updated.find("brew shellenv").unwrap();
        let tm_pos = updated.find(BLOCK_START).unwrap();
        assert!(
            tm_pos > brew_pos,
            "token-matrix PATH block must be placed after brew shellenv:\n{updated}"
        );
        assert_eq!(updated.matches(BLOCK_START).count(), 1);
    }

    #[test]
    fn per_cli_expected_dir_avoids_windows_codex_self_shadow_false_positive() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_official = tmp.path().join("OpenAI").join("Codex").join("bin");
        let local_bin = tmp.path().join(".local").join("bin");
        std::fs::create_dir_all(&codex_official).unwrap();
        std::fs::create_dir_all(&local_bin).unwrap();
        std::fs::write(codex_official.join("codex.exe"), b"codex").unwrap();
        std::fs::write(local_bin.join("claude.exe"), b"claude").unwrap();

        let shadowed = detect_shadowed_clis_by_expected_dir(
            &[
                ("codex", codex_official.as_path()),
                ("claude", local_bin.as_path()),
                ("agy", local_bin.as_path()),
            ],
            &[codex_official.clone(), local_bin.clone()],
            true,
        );
        assert!(
            shadowed.is_empty(),
            "Codex official dir before ~/.local/bin must NOT trigger false shadow warning: {shadowed:?}"
        );
    }


    #[test]
    fn detects_shadowed_cli_binaries_before_managed_dir_only() {
        let tmp = tempfile::tempdir().unwrap();
        let old_dir = tmp.path().join("old-npm");
        let managed = tmp.path().join("managed");
        let after_dir = tmp.path().join("after");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::create_dir_all(&after_dir).unwrap();
        std::fs::write(old_dir.join("codex"), b"old").unwrap();
        std::fs::write(managed.join("codex"), b"managed").unwrap();
        std::fs::write(after_dir.join("claude"), b"ignored-after").unwrap();

        let shadowed = detect_shadowed_clis_in_dirs(
            &managed,
            &[old_dir.clone(), managed.clone(), after_dir],
            &["codex", "claude", "agy"],
            false,
        );
        assert_eq!(shadowed.len(), 1);
        assert_eq!(shadowed[0].binary_name, "codex");
        assert_eq!(shadowed[0].shadowing_path, old_dir.join("codex"));
    }

    #[test]
    fn windows_path_removal_is_case_and_slash_insensitive() {
        let existing = r"C:\Users\Alice\AppData\Local\TokenMatrix\bin\;C:\Windows\System32;C:\Git\cmd";
        let removed =
            remove_semicolon_path(existing, r"c:\users\alice\appdata\local\tokenmatrix\bin");
        assert_eq!(removed, r"C:\Windows\System32;C:\Git\cmd");
    }

    #[test]
    fn posix_profile_block_removal_restores_original_content() {
        let original = "export FOO=1\n";
        let with_block = upsert_posix_profile_block(original, Path::new("/Users/alice/.local/bin"));
        assert!(with_block.contains(BLOCK_START));
        let cleaned = remove_posix_profile_block(&with_block);
        assert_eq!(cleaned, original);
        assert_eq!(remove_posix_profile_block(original), original);
    }

    #[cfg(unix)]
    #[test]
    fn unix_shell_profiles_atomically_replace_readonly_and_tolerate_unwritable_secondary() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin_dir = home.join(".local").join("bin");

        // 1) 主 Shell (.zshrc) 为 0444 只读（模拟 root:staff 644），应保留 .tm-orig 并原子替换为 0644 可写
        let zshrc = home.join(".zshrc");
        std::fs::write(&zshrc, "export CONDA_INIT=1\n").unwrap();
        std::fs::set_permissions(&zshrc, std::fs::Permissions::from_mode(0o444)).unwrap();

        // 2) .zprofile 为 dotfiles 软链，应保持软链不断裂并写入目标文件
        let dot_dir = home.join("dotfiles");
        std::fs::create_dir_all(&dot_dir).unwrap();
        let real_zprofile = dot_dir.join("zprofile");
        std::fs::write(&real_zprofile, "# dot zprofile\n").unwrap();
        let zprofile = home.join(".zprofile");
        std::os::unix::fs::symlink(&real_zprofile, &zprofile).unwrap();

        // 3) 辅助 Shell (.bash_profile) 指向只读目录内的目标（模拟不可写外卷），在 zsh 登录下应降级为 warning 不阻断
        let ro_dir = home.join("readonly-store");
        std::fs::create_dir_all(&ro_dir).unwrap();
        let ro_bash = ro_dir.join("bash_profile");
        std::fs::write(&ro_bash, "# nix store bash\n").unwrap();
        std::fs::set_permissions(&ro_bash, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let bash_profile = home.join(".bash_profile");
        std::os::unix::fs::symlink(&ro_bash, &bash_profile).unwrap();

        let warnings =
            ensure_unix_shell_profiles_in_home(home, &bin_dir, Some("/bin/zsh")).unwrap();

        // 还原只读目录权限以便 tempdir 干净回收
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755));

        assert!(
            std::fs::read_to_string(&zshrc).unwrap().contains(BLOCK_START),
            "只读 .zshrc 应被原子替换并写入 PATH 块"
        );
        assert!(home.join(".zshrc.tm-orig").is_file(), "只读 .zshrc 应留存首次 .tm-orig 备份");
        let mode = std::fs::metadata(&zshrc).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, ".zshrc 不得被强改为 0600");
        assert!(
            std::fs::symlink_metadata(&zprofile)
                .unwrap()
                .file_type()
                .is_symlink(),
            ".zprofile 软链必须保持不断裂"
        );
        assert!(std::fs::read_to_string(&real_zprofile).unwrap().contains(BLOCK_START));
        assert!(
            warnings.iter().any(|w| w.contains(".bash_profile")),
            "不可写辅助 .bash_profile 应产生降级告警而不阻断安装: {warnings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_shell_profiles_create_bashrc_and_fish_conf_for_linux_shells() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin_dir = home.join(".local").join("bin");

        // 1) bash 登录环境：即便初始目录为空，也应创建 .bashrc 与 .profile
        ensure_unix_shell_profiles_in_home(home, &bin_dir, Some("/bin/bash")).unwrap();
        assert!(std::fs::read_to_string(home.join(".bashrc"))
            .unwrap()
            .contains(BLOCK_START));
        assert!(std::fs::read_to_string(home.join(".profile"))
            .unwrap()
            .contains(BLOCK_START));

        // 2) fish 登录环境：应创建 ~/.config/fish/conf.d/token-matrix.fish
        let tmp_fish = tempfile::tempdir().unwrap();
        let fish_home = tmp_fish.path();
        let fish_bin = fish_home.join(".local").join("bin");
        ensure_unix_shell_profiles_in_home(fish_home, &fish_bin, Some("/usr/bin/fish")).unwrap();
        let fish_conf = std::fs::read_to_string(
            fish_home.join(".config/fish/conf.d/token-matrix.fish"),
        )
        .unwrap();
        assert!(fish_conf.contains("fish_add_path --prepend"));
        assert!(fish_conf.contains(&fish_bin.display().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn posix_multi_dir_block_keeps_local_and_grok_bin_and_ignores_same_canonical_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let local_bin = home.join(".local").join("bin");
        let grok_bin = home.join(".grok").join("bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        std::fs::create_dir_all(&grok_bin).unwrap();

        let dirs = vec![local_bin.clone(), grok_bin.clone()];
        let once = upsert_posix_profile_block_dirs("export EXISTING=1\n", &dirs);
        let twice = upsert_posix_profile_block_dirs(&once, &dirs);
        assert_eq!(once, twice);
        assert_eq!(once.matches(BLOCK_START).count(), 1);
        assert!(once.contains(&local_bin.display().to_string()));
        assert!(once.contains(&grok_bin.display().to_string()));

        // ~/.local/bin/grok -> ~/.grok/bin/grok 指向同一真实文件时不应误报遮蔽
        let real_grok = grok_bin.join("grok");
        std::fs::write(&real_grok, b"grok-real").unwrap();
        std::os::unix::fs::symlink(&real_grok, local_bin.join("grok")).unwrap();

        let shadowed = detect_shadowed_clis_by_expected_dir(
            &[("grok", grok_bin.as_path())],
            &[local_bin.clone(), grok_bin.clone()],
            false,
        );
        assert!(
            shadowed.is_empty(),
            "指向同一真实文件的 ~/.local/bin/grok 软链不得误报遮蔽: {shadowed:?}"
        );

        // 独立旧版二进制位于前方目录时必须检出遮蔽
        let stale_dir = tmp.path().join("old-grok");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(stale_dir.join("grok"), b"old-grok").unwrap();
        let real_shadow = detect_shadowed_clis_by_expected_dir(
            &[("grok", grok_bin.as_path())],
            &[stale_dir.clone(), local_bin, grok_bin.clone()],
            false,
        );
        assert_eq!(real_shadow.len(), 1);
        assert_eq!(real_shadow[0].shadowing_path, stale_dir.join("grok"));
    }
}

