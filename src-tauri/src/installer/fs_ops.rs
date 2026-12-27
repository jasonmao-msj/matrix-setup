use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 跨平台原子写入的 Unix 文件权限策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePermPolicy {
    /// 敏感凭据/配置（如含 API Key 的配置文件与交接文件）：固定 `0600`。
    Secret0600,
    /// 常规用户文件（如 Shell Profile、`setup-state.json`）：
    /// 若目标已存在则保留原权限并确保属主可读写 `(old_mode & 0o777) | 0o600`；新建时使用给定默认权限（通常 `0o644`）。
    PreserveOrDefault(u32),
    /// 可执行脚本/二进制：固定 `0755`。
    Executable0755,
}

/// 原子写入选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOptions {
    pub perm: FilePermPolicy,
    /// Unix 下若目标非 symlink 且当前用户无原地写权限（例如历史 `sudo` 留下的 `root:staff 0644` 文件），
    /// 在父目录可写的情况下，仅当 `<path><suffix>` 尚不存在时先执行一次无空窗 `fs::copy` 留档，再原子 `persist` 替换。
    pub backup_readonly_suffix: Option<&'static str>,
}

impl WriteOptions {
    pub const fn secret_0600() -> Self {
        Self {
            perm: FilePermPolicy::Secret0600,
            backup_readonly_suffix: None,
        }
    }

    pub const fn preserve_or_default(default_mode: u32) -> Self {
        Self {
            perm: FilePermPolicy::PreserveOrDefault(default_mode),
            backup_readonly_suffix: None,
        }
    }

    pub const fn preserve_or_default_with_readonly_backup(
        default_mode: u32,
        suffix: &'static str,
    ) -> Self {
        Self {
            perm: FilePermPolicy::PreserveOrDefault(default_mode),
            backup_readonly_suffix: Some(suffix),
        }
    }

    pub const fn executable_0755() -> Self {
        Self {
            perm: FilePermPolicy::Executable0755,
            backup_readonly_suffix: None,
        }
    }
}

/// Windows 杀毒软件实时扫描 / 文件索引器瞬态句柄锁对应的标准退避表（总计约 3.05s）。
const FILE_PERSIST_RETRY_DELAYS_MS: &[u64] = &[50, 100, 200, 400, 800, 1500];

/// 目录级原子提交（如 Codex Standalone 版本目录、下载制品落盘）退避表（总计约 4.25s）。
const RENAME_RETRY_DELAYS_MS: &[u64] = &[50, 100, 200, 400, 800, 1200, 1500];

/// 判断 I/O 错误是否属于可退避重试的瞬态锁竞争：
/// - Windows: `5` (`ERROR_ACCESS_DENIED`), `32` (`ERROR_SHARING_VIOLATION`),
///   `33` (`ERROR_LOCK_VIOLATION`), `145` (`ERROR_DIR_NOT_EMPTY`)
/// - 跨平台测试兼容：`PermissionDenied`（仅当非确定性权限缺失时经有限退避收敛）
pub(crate) fn is_retryable_lock_error(err: &io::Error) -> bool {
    if let Some(code) = err.raw_os_error() {
        #[cfg(windows)]
        if matches!(code, 5 | 32 | 33 | 145) {
            return true;
        }
        #[cfg(not(windows))]
        let _ = code;
    }
    #[cfg(windows)]
    {
        matches!(err.kind(), io::ErrorKind::PermissionDenied)
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

fn is_retryable_code_or_error(err: &io::Error) -> bool {
    if is_retryable_lock_error(err) {
        return true;
    }
    // 便于在非 Windows 平台上通过 `io::Error::from_raw_os_error(5 | 32 | 33 | 145)` 注入模拟 Windows 锁错误做单测
    #[cfg(test)]
    if let Some(code) = err.raw_os_error() {
        if matches!(code, 5 | 32 | 33 | 145) {
            return true;
        }
    }
    false
}

/// 若目标文件带有只读属性（例如 Windows `FILE_ATTRIBUTE_READONLY`，`MoveFileExW` 会必报 `os error 5`），
/// 尝试剥离只读属性以便原子覆盖。
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_if_needed(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let mut perms = meta.permissions();
    if !perms.readonly() {
        return false;
    }
    perms.set_readonly(false);
    fs::set_permissions(path, perms).is_ok()
}

/// 解析写入目标路径：
/// 若 `path` 为符号链接（例如 dotfiles / GNU Stow / Nix 管理的 `~/.zshrc`），
/// 解析其真实目标路径以防原子 `persist` 覆盖掉符号链接本身。
fn resolve_write_target(path: &Path) -> Result<(PathBuf, bool), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if let Ok(canon) = fs::canonicalize(path) {
                return Ok((canon, true));
            }
            // 悬空软链：沿 link target 解析相对路径，确保仍写入软链指向处而非替换软链
            let link_target = fs::read_link(path)
                .map_err(|e| format!("读取符号链接 {} 失败: {e}", path.display()))?;
            let resolved = if link_target.is_absolute() {
                link_target
            } else {
                path.parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(link_target)
            };
            Ok((resolved, true))
        }
        _ => Ok((path.to_path_buf(), false)),
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(unix)]
fn resolve_unix_mode(target: &Path, policy: FilePermPolicy) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    match policy {
        FilePermPolicy::Secret0600 => 0o600,
        FilePermPolicy::Executable0755 => 0o755,
        FilePermPolicy::PreserveOrDefault(default_mode) => fs::metadata(target)
            .map(|m| (m.permissions().mode() & 0o777) | 0o600)
            .unwrap_or(default_mode),
    }
}

/// 跨平台受控原子写文件：
/// 1. 保留 dotfiles 符号链接（对真实目标执行同目录原子替换）；
/// 2. 遵循显式权限策略（绝不误将 `.zshrc` 锁成 `0600`）；
/// 3. Unix 下若原非软链文件不可原地写（如 `root:staff 0644`）且配置了 `backup_readonly_suffix`，
///    在父目录可写的前提下无空窗首次 `fs::copy` 留存原档再原子 `persist` 替换；
/// 4. Windows 下自动剥离 `FILE_ATTRIBUTE_READONLY` 并对杀软/索引器瞬态锁（`os error 5/32/33`）退避重试。
pub fn atomic_write_bytes(path: &Path, content: &[u8], opts: WriteOptions) -> Result<(), String> {
    let (target, is_symlink) = resolve_write_target(path)?;
    let parent = target
        .parent()
        .ok_or_else(|| format!("无效文件路径: {}", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;

    #[cfg(unix)]
    let desired_mode = resolve_unix_mode(&target, opts.perm);

    // Unix 下检测非软链不可写文件（如历史 sudo 留下的 root-owned 或 0444 文件），无空窗首次备份
    #[cfg(unix)]
    if !is_symlink && target.is_file() {
        if let Some(suffix) = opts.backup_readonly_suffix {
            if let Err(open_err) = fs::OpenOptions::new().write(true).open(&target) {
                if open_err.kind() == io::ErrorKind::PermissionDenied {
                    let bak = append_suffix(&target, suffix);
                    if !bak.exists() {
                        let _ = fs::copy(&target, &bak);
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (is_symlink, opts.backup_readonly_suffix);

    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("创建临时文件失败 ({}): {e}", target.display()))?;
    tmp.write_all(content)
        .map_err(|e| format!("写入临时文件失败 ({}): {e}", target.display()))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("落盘同步文件失败 ({}): {e}", target.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(desired_mode));
    }

    let mut pending = tmp;
    for attempt in 0..=FILE_PERSIST_RETRY_DELAYS_MS.len() {
        match pending.persist(&target) {
            Ok(_) => return Ok(()),
            Err(persist_err) => {
                let err = persist_err.error;
                pending = persist_err.file;

                // Windows 上只读目标会导致 MoveFileExW 持续报 os error 5；剥离后立即重试
                #[cfg(windows)]
                if err.raw_os_error() == Some(5) || err.kind() == io::ErrorKind::PermissionDenied {
                    if clear_readonly_if_needed(&target) && attempt < FILE_PERSIST_RETRY_DELAYS_MS.len() {
                        thread::sleep(Duration::from_millis(FILE_PERSIST_RETRY_DELAYS_MS[attempt]));
                        continue;
                    }
                }

                if attempt < FILE_PERSIST_RETRY_DELAYS_MS.len() && is_retryable_code_or_error(&err) {
                    thread::sleep(Duration::from_millis(FILE_PERSIST_RETRY_DELAYS_MS[attempt]));
                    continue;
                }

                return Err(format!("提交文件 {} 失败: {err}", target.display()));
            }
        }
    }

    Err(format!("提交文件 {} 失败: 超过重试上限", target.display()))
}

/// 可注入底层重命名操作的退避重试实现（便于跨平台 100% 确定性单测 Windows 瞬态锁）。
pub(crate) fn rename_with_retry_inner<F>(
    from: &Path,
    to: &Path,
    delays_ms: &[u64],
    mut rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    for attempt in 0..=delays_ms.len() {
        match rename_fn(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                if err.raw_os_error() == Some(5) || err.kind() == io::ErrorKind::PermissionDenied {
                    let _ = clear_readonly_if_needed(to);
                }
                if attempt < delays_ms.len() && is_retryable_code_or_error(&err) {
                    let wait = delays_ms[attempt];
                    if wait > 0 {
                        thread::sleep(Duration::from_millis(wait));
                    }
                    continue;
                }
                return Err(format!(
                    "重命名 {} -> {} 失败: {err}",
                    from.display(),
                    to.display()
                ));
            }
        }
    }
    Err(format!(
        "重命名 {} -> {} 失败: 超过重试上限",
        from.display(),
        to.display()
    ))
}

/// 跨平台带退避重试的文件/目录重命名原语（吸收 Windows Defender / 索引器瞬态 `os error 5/32/33/145`）。
pub fn rename_with_retry(from: &Path, to: &Path) -> Result<(), String> {
    rename_with_retry_inner(from, to, RENAME_RETRY_DELAYS_MS, |a, b| fs::rename(a, b))
}

/// 可注入重命名操作的目录级原子提交（移走旧目录 -> 提交新目录 -> 失败回滚旧目录，绝不吞错）。
pub(crate) fn atomic_commit_dir_with_retry_inner<F>(
    staging_dir: &Path,
    target_dir: &Path,
    delays_ms: &[u64],
    mut rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let mut retired_path: Option<PathBuf> = None;

    if target_dir.exists() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let name = target_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dir");
        let retired = target_dir.with_file_name(format!(
            ".retired.{name}.{}.{ts}",
            std::process::id()
        ));
        rename_with_retry_inner(target_dir, &retired, delays_ms, &mut rename_fn).map_err(|e| {
            let _ = fs::remove_dir_all(staging_dir);
            format!(
                "移走旧目录 {} 失败: {e}",
                target_dir.display()
            )
        })?;
        retired_path = Some(retired);
    }

    if let Err(err) = rename_with_retry_inner(staging_dir, target_dir, delays_ms, &mut rename_fn) {
        if let Some(ref retired) = retired_path {
            let _ = rename_with_retry_inner(retired, target_dir, delays_ms, &mut rename_fn);
        }
        let _ = fs::remove_dir_all(staging_dir);
        return Err(err);
    }

    if let Some(retired) = retired_path {
        let _ = fs::remove_dir_all(&retired);
    }
    Ok(())
}

/// 原子提交暂存目录至目标版本目录（支持 Windows 杀软瞬态锁退避重试、旧目录原子退让与失败回滚）。
pub fn atomic_commit_dir_with_retry(staging_dir: &Path, target_dir: &Path) -> Result<(), String> {
    atomic_commit_dir_with_retry_inner(staging_dir, target_dir, RENAME_RETRY_DELAYS_MS, |a, b| {
        fs::rename(a, b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn atomic_write_respects_permission_policies_and_preserves_existing_mode() {
        let tmp = tempfile::tempdir().unwrap();

        let secret = tmp.path().join("secret.json");
        atomic_write_bytes(&secret, b"{\"k\":\"v\"}", WriteOptions::secret_0600()).unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "{\"k\":\"v\"}");

        let profile = tmp.path().join(".zshrc");
        atomic_write_bytes(
            &profile,
            b"export PATH=\"$HOME/.local/bin:$PATH\"\n",
            WriteOptions::preserve_or_default(0o644),
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let secret_mode = fs::metadata(&secret).unwrap().permissions().mode() & 0o777;
            assert_eq!(secret_mode, 0o600);
            let profile_mode = fs::metadata(&profile).unwrap().permissions().mode() & 0o777;
            assert_eq!(profile_mode, 0o644);

            // 若已有文件权限为 0640，再次写入应保留 group read (0640) 而非强改 0600
            fs::set_permissions(&profile, fs::Permissions::from_mode(0o640)).unwrap();
            atomic_write_bytes(&profile, b"# updated\n", WriteOptions::preserve_or_default(0o644))
                .unwrap();
            let preserved = fs::metadata(&profile).unwrap().permissions().mode() & 0o777;
            assert_eq!(preserved, 0o640);
        }
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_replaces_readonly_file_with_one_time_backup_and_no_overwrite() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let zshrc = tmp.path().join(".zshrc");
        fs::write(&zshrc, "# original conda init\n").unwrap();
        fs::set_permissions(&zshrc, fs::Permissions::from_mode(0o444)).unwrap();

        atomic_write_bytes(
            &zshrc,
            b"# original conda init\nexport PATH=\"$HOME/.local/bin:$PATH\"\n",
            WriteOptions::preserve_or_default_with_readonly_backup(0o644, ".tm-orig"),
        )
        .unwrap();

        let bak = tmp.path().join(".zshrc.tm-orig");
        assert!(bak.is_file(), "首次替换只读文件应保留 .tm-orig 备份");
        assert_eq!(fs::read_to_string(&bak).unwrap(), "# original conda init\n");
        let mode = fs::metadata(&zshrc).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "替换后应恢复属主可读写 (0444 | 0600 = 0644)");

        // 二次设为只读再写入时，绝不覆盖已有 .tm-orig
        fs::set_permissions(&zshrc, fs::Permissions::from_mode(0o444)).unwrap();
        atomic_write_bytes(
            &zshrc,
            b"# second update\n",
            WriteOptions::preserve_or_default_with_readonly_backup(0o644, ".tm-orig"),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), "# original conda init\n");
        assert_eq!(fs::read_to_string(&zshrc).unwrap(), "# second update\n");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_dotfiles_symlink_without_breaking_link() {
        let tmp = tempfile::tempdir().unwrap();
        let dotfiles = tmp.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let real_rc = dotfiles.join("zshrc");
        fs::write(&real_rc, "# from dotfiles\n").unwrap();

        let link_rc = tmp.path().join(".zshrc");
        std::os::unix::fs::symlink(&real_rc, &link_rc).unwrap();

        atomic_write_bytes(
            &link_rc,
            b"# from dotfiles\nexport PATH=\"$HOME/.local/bin:$PATH\"\n",
            WriteOptions::preserve_or_default_with_readonly_backup(0o644, ".tm-orig"),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link_rc)
                .unwrap()
                .file_type()
                .is_symlink(),
            "dotfiles 符号链接本身必须保持为 symlink 不被替换成普通文件"
        );
        assert_eq!(
            fs::read_to_string(&real_rc).unwrap(),
            "# from dotfiles\nexport PATH=\"$HOME/.local/bin:$PATH\"\n"
        );
    }

    #[test]
    fn rename_with_retry_absorbs_transient_windows_lock_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("staging");
        let dst = tmp.path().join("release");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("codex.exe"), b"bin").unwrap();

        let calls = Cell::new(0usize);
        let transient_codes = [5, 32, 33, 145];
        rename_with_retry_inner(&src, &dst, &[0, 0, 0, 0, 0], |a, b| {
            let n = calls.get();
            calls.set(n + 1);
            if n < transient_codes.len() {
                Err(io::Error::from_raw_os_error(transient_codes[n]))
            } else {
                fs::rename(a, b)
            }
        })
        .unwrap();

        assert_eq!(calls.get(), 5);
        assert!(dst.join("codex.exe").is_file());
        assert!(!src.exists());
    }

    #[test]
    fn atomic_commit_dir_retires_existing_and_rolls_back_on_final_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("0.177.4-x86_64-pc-windows-msvc");
        let staging = tmp.path().join(".staging.0.177.4");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("marker.txt"), b"old-good").unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("marker.txt"), b"new-ver").unwrap();

        // 模拟：移走旧目录成功，但提交 staging 持续返回 os error 5 -> 应回滚旧目录且清理 staging
        let res = atomic_commit_dir_with_retry_inner(&staging, &target, &[0, 0], |a, b| {
            if a == staging {
                Err(io::Error::from_raw_os_error(5))
            } else {
                fs::rename(a, b)
            }
        });
        assert!(res.is_err());
        assert_eq!(
            fs::read_to_string(target.join("marker.txt")).unwrap(),
            "old-good",
            "提交失败时必须回滚恢复原有版本目录"
        );
        assert!(!staging.exists(), "提交失败后应清理残留 staging 目录");

        // 再次重试，移走旧目录遇 1 次 os error 32 后成功、提交 staging 遇 2 次 os error 5 后成功
        let staging2 = tmp.path().join(".staging.0.177.4.retry");
        fs::create_dir_all(&staging2).unwrap();
        fs::write(staging2.join("marker.txt"), b"new-ver-ok").unwrap();
        let old_attempts = Cell::new(0usize);
        let new_attempts = Cell::new(0usize);
        atomic_commit_dir_with_retry_inner(&staging2, &target, &[0, 0, 0], |a, b| {
            if a == target {
                let n = old_attempts.get();
                old_attempts.set(n + 1);
                if n == 0 {
                    return Err(io::Error::from_raw_os_error(32));
                }
            } else if a == staging2 {
                let n = new_attempts.get();
                new_attempts.set(n + 1);
                if n < 2 {
                    return Err(io::Error::from_raw_os_error(5));
                }
            }
            fs::rename(a, b)
        })
        .unwrap();
        assert_eq!(fs::read_to_string(target.join("marker.txt")).unwrap(), "new-ver-ok");
        assert!(!staging2.exists());
    }
}
