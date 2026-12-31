use crate::bundle::ComponentId;
use crate::installer::desktop::parse_normalized_semver;
use crate::installer::preflight;
use flate2::read::GzDecoder;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tar::Archive;

#[derive(Debug, Clone)]
pub struct InstalledCli {
    pub id: ComponentId,
    pub binary_path: PathBuf,
    pub version: String,
    pub install_method: &'static str,
}

#[derive(Debug, Clone)]
pub enum CliReuseDecision {
    Reuse {
        binary_path: PathBuf,
        version: String,
        install_method: &'static str,
    },
    NeedsInstall {
        existing_version: Option<String>,
        reason: String,
    },
}

pub fn binary_filename(id: ComponentId) -> &'static str {
    #[cfg(windows)]
    {
        match id {
            ComponentId::Codex => "codex.exe",
            ComponentId::Claude => "claude.exe",
            ComponentId::Agy => "agy.exe",
            ComponentId::Grok => "grok.exe",
            _ => unreachable!("only CLI components use managed binary filenames"),
        }
    }
    #[cfg(not(windows))]
    {
        match id {
            ComponentId::Codex => "codex",
            ComponentId::Claude => "claude",
            ComponentId::Agy => "agy",
            ComponentId::Grok => "grok",
            _ => unreachable!("only CLI components use managed binary filenames"),
        }
    }
}

pub fn rust_target_triple(bundle_target: &str) -> &'static str {
    match bundle_target {
        "windows-x64" => "x86_64-pc-windows-msvc",
        "windows-arm64" => "aarch64-pc-windows-msvc",
        "macos-arm64" => "aarch64-apple-darwin",
        "macos-x64" => "x86_64-apple-darwin",
        "linux-x64" => "x86_64-unknown-linux-musl",
        "linux-arm64" => "aarch64-unknown-linux-musl",
        _ => {
            #[cfg(all(windows, target_arch = "aarch64"))]
            {
                "aarch64-pc-windows-msvc"
            }
            #[cfg(all(windows, not(target_arch = "aarch64")))]
            {
                "x86_64-pc-windows-msvc"
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                "aarch64-apple-darwin"
            }
            #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
            {
                "x86_64-apple-darwin"
            }
            #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
            {
                "aarch64-unknown-linux-musl"
            }
            #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
            {
                "x86_64-unknown-linux-musl"
            }
        }
    }
}

/// 返回指定 CLI 的官方标准入口绝对路径。
pub fn official_cli_binary_path(
    id: ComponentId,
    home: &Path,
    local_app_data: Option<&Path>,
) -> PathBuf {
    match id {
        ComponentId::Codex => {
            preflight::codex_visible_bin_dir(home, local_app_data).join(binary_filename(id))
        }
        ComponentId::Claude | ComponentId::Agy => {
            preflight::user_local_bin_dir(home).join(binary_filename(id))
        }
        ComponentId::Grok => preflight::grok_bin_dir(home).join(binary_filename(id)),
        _ => unreachable!("only CLI components have official binary paths"),
    }
}

/// 探测指定 CLI 在官方标准路径（或调用方提供的目录）下是否存在可执行文件。
pub fn detect_official_cli(
    id: ComponentId,
    home: &Path,
    local_app_data: Option<&Path>,
) -> Option<PathBuf> {
    if !id.is_cli() {
        return None;
    }
    let primary = official_cli_binary_path(id, home, local_app_data);
    if primary.is_file() {
        return Some(primary);
    }
    None
}

/// 探测指定 CLI：优先检查传入 `bin_dir`（保障隔离目录与测试不串读宿主机），
/// 当 `bin_dir` 为当前用户默认 `~/.local/bin` 时同步探测 Grok (`~/.grok/bin`) 与 Windows Codex (`%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`) 官方目录。
pub fn detect_managed_cli(id: ComponentId, bin_dir: &Path) -> Option<PathBuf> {
    if !id.is_cli() {
        return None;
    }
    let direct = bin_dir.join(binary_filename(id));
    if direct.is_file() {
        return Some(direct);
    }
    if id == ComponentId::Grok {
        if let Some(home) = dirs::home_dir() {
            if bin_dir == preflight::user_local_bin_dir(&home) {
                if let Some(official) = detect_official_cli(id, &home, None) {
                    return Some(official);
                }
            }
        }
    }
    #[cfg(windows)]
    if id == ComponentId::Codex {
        if let Some(home) = dirs::home_dir() {
            if bin_dir == preflight::user_local_bin_dir(&home) {
                let local_app = dirs::data_local_dir();
                if let Some(official) = detect_official_cli(id, &home, local_app.as_deref()) {
                    return Some(official);
                }
            }
        }
    }
    None
}

/// 按 OpenAI 官方 `install.sh` / `install.ps1` 的完整契约核验 Codex 包目录结构（`codex-package.json` 及全部伴生运行库）。
pub fn validate_codex_package_dir(package_dir: &Path) -> Result<(), String> {
    if !package_dir.is_dir() {
        return Err(format!("Codex 包目录不存在: {}", package_dir.display()));
    }
    let meta_path = package_dir.join("codex-package.json");
    let metadata_raw = fs::read_to_string(&meta_path).map_err(|_| {
        format!(
            "Codex 安装包不完整，缺少 codex-package.json（{}）",
            package_dir.display()
        )
    })?;
    let meta_json: serde_json::Value = serde_json::from_str(&metadata_raw)
        .map_err(|e| format!("codex-package.json 解析失败: {e}"))?;
    let has_exec_server = meta_json.get("execServer").is_some()
        || metadata_raw.contains("\"execServer\"");

    #[cfg(windows)]
    let mut expected: Vec<&str> = vec![
        "bin/codex.exe",
        "bin/codex-code-mode-host.exe",
        "codex-path/rg.exe",
        "codex-resources/codex-command-runner.exe",
        "codex-resources/codex-windows-sandbox-setup.exe",
    ];
    #[cfg(windows)]
    if has_exec_server {
        expected.push("bin/codex-exec-server.exe");
    }

    #[cfg(not(windows))]
    let mut expected: Vec<&str> = vec![
        "bin/codex",
        "bin/codex-code-mode-host",
        "codex-path/rg",
    ];
    #[cfg(not(windows))]
    if has_exec_server {
        expected.push("bin/codex-exec-server");
    }
    #[cfg(target_os = "linux")]
    expected.push("codex-resources/bwrap");

    for rel in expected {
        let p = rel
            .split('/')
            .fold(package_dir.to_path_buf(), |acc, seg| acc.join(seg));
        if !p.is_file() {
            return Err(format!(
                "Codex 官方完整包缺少必需文件 `{rel}`（位于 {}）",
                package_dir.display()
            ));
        }
    }
    Ok(())
}

/// 校验给定的 `codex` 可执行文件是否背后对应完整的官方本地包（彻底杜绝 `this CLI has no complete local package`）。
pub fn verify_codex_binary_package_integrity(binary_path: &Path) -> Result<PathBuf, String> {
    if !binary_path.is_file() {
        return Err(format!("未找到 Codex 可执行文件: {}", binary_path.display()));
    }
    let resolved = fs::canonicalize(binary_path).unwrap_or_else(|_| binary_path.to_path_buf());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(parent) = resolved.parent() {
        candidates.push(parent.to_path_buf());
        if let Some(grand) = parent.parent() {
            candidates.push(grand.to_path_buf());
        }
    }
    for cand in &candidates {
        if cand.join("codex-package.json").is_file() {
            validate_codex_package_dir(cand)?;
            return Ok(cand.clone());
        }
    }
    // 兼容部分外部包管理器（如 Homebrew/npm platform package）尚未采用 codex-package.json 时的结构识别
    // 若缺少 codex-package.json 且不是标准完整包，则返回明确报错以便触发升级为官方 Standalone 完整包
    Err(format!(
        "Codex ({}) 缺少完整本地包元数据 codex-package.json（可能导致后台 Daemon 报错 this CLI has no complete local package）",
        resolved.display()
    ))
}

/// 从 CLI `--version` 输出中提取首个合法语义版本号（例如 `codex-cli 0.177.4` -> `0.177.4`）。
pub fn extract_semver_from_version_output(output: &str) -> Option<String> {
    for token in output.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
        let trimmed = cleaned.trim_start_matches(['v', 'V']);
        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
            && trimmed.contains('.')
            && parse_normalized_semver(trimmed).is_some()
        {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Claude Code 探针及新一代主推模型（`claude-fable-5-2` / `claude-opus-5-6` / `claude-sonnet-5-6`）
/// 与网关动态发现均要求现代版 Claude Code（Anthropic 上游已对新模型硬性要求 >= 2.1.290）；
/// 复用低于该底线的旧版（如 v1.0.103 或 Homebrew v2.1.126）会在关 4 探针直接 400/参数报错，故内置硬下限 2.1.290。
pub const CLAUDE_PROBE_MIN_VERSION: &str = "2.1.290";

/// 计算 Claude Code 生效最低版本下限：不得低于探针自身依赖的 `CLAUDE_PROBE_MIN_VERSION`。
pub fn clamp_claude_min_version(remote_min: Option<&str>) -> String {
    if let Some(raw) = remote_min.map(str::trim).filter(|s| !s.is_empty()) {
        if let (Some(rem), Some(floor)) = (
            parse_normalized_semver(raw),
            parse_normalized_semver(CLAUDE_PROBE_MIN_VERSION),
        ) {
            if rem.cmp_precedence(&floor).is_ge() {
                return raw.to_owned();
            }
        }
    }
    CLAUDE_PROBE_MIN_VERSION.to_owned()
}

/// 判断本机已安装的 CLI 是否满足复用条件：
/// 版本落在 `[min_version, max_version]` 区间（留空表示该侧不限制）且健康完整（Codex 必须拥有完整本地包，
/// Claude Code 必须至少满足内置探针参数下限 `CLAUDE_PROBE_MIN_VERSION`）。
pub fn evaluate_cli_reuse(
    id: ComponentId,
    candidate_binary: &Path,
    version_output: &str,
    min_version: Option<&str>,
    max_version: Option<&str>,
    install_method: &'static str,
) -> CliReuseDecision {
    let Some(parsed_str) = extract_semver_from_version_output(version_output) else {
        return CliReuseDecision::NeedsInstall {
            existing_version: None,
            reason: format!("无法解析本机 {} 版本输出", id.title()),
        };
    };
    let Some(actual_ver) = parse_normalized_semver(&parsed_str) else {
        return CliReuseDecision::NeedsInstall {
            existing_version: Some(parsed_str),
            reason: "版本格式无法比较，执行标准安装".into(),
        };
    };

    if id == ComponentId::Claude {
        let effective_min_str = clamp_claude_min_version(min_version);
        if let Some(effective_min) = parse_normalized_semver(&effective_min_str) {
            if actual_ver.cmp_precedence(&effective_min).is_lt() {
                return CliReuseDecision::NeedsInstall {
                    existing_version: Some(parsed_str.clone()),
                    reason: format!("本机版本 v{parsed_str} 低于最低要求 v{effective_min_str}"),
                };
            }
        }
    } else if let Some(min_raw) = min_version.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(min_ver) = parse_normalized_semver(min_raw) else {
            return CliReuseDecision::NeedsInstall {
                existing_version: Some(parsed_str),
                reason: format!("最低版本限制 '{min_raw}' 格式无效，执行标准安装"),
            };
        };
        if actual_ver.cmp_precedence(&min_ver).is_lt() {
            return CliReuseDecision::NeedsInstall {
                existing_version: Some(parsed_str.clone()),
                reason: format!("本机版本 v{parsed_str} 低于最低要求 v{min_raw}"),
            };
        }
    }

    if let Some(max_raw) = max_version.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(max_ver) = parse_normalized_semver(max_raw) else {
            return CliReuseDecision::NeedsInstall {
                existing_version: Some(parsed_str),
                reason: format!("最高版本限制 '{max_raw}' 格式无效，执行标准安装"),
            };
        };
        if actual_ver.cmp_precedence(&max_ver).is_gt() {
            return CliReuseDecision::NeedsInstall {
                existing_version: Some(parsed_str.clone()),
                reason: format!("本机版本 v{parsed_str} 高于最高限制 v{max_raw}"),
            };
        }
    }

    // 拒绝复用 npm / PowerShell 脚本包装入口（.cmd/.bat/.ps1），避免参数转义、PATH 冲突及与受管原生可执行文件不一致
    if let Some(ext) = candidate_binary.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("cmd")
            || ext.eq_ignore_ascii_case("bat")
            || ext.eq_ignore_ascii_case("ps1")
        {
            return CliReuseDecision::NeedsInstall {
                existing_version: Some(parsed_str),
                reason: format!(
                    "本机 {} 为脚本包装入口（.{}），升级为官方原生可执行文件以确保稳定性",
                    id.title(),
                    ext
                ),
            };
        }
    }

    if id == ComponentId::Codex {
        if let Err(pkg_err) = verify_codex_binary_package_integrity(candidate_binary) {
            return CliReuseDecision::NeedsInstall {
                existing_version: Some(parsed_str),
                reason: pkg_err,
            };
        }
    }

    CliReuseDecision::Reuse {
        binary_path: candidate_binary.to_path_buf(),
        version: parsed_str,
        install_method,
    }
}

/// 获取排他性 `install.lock` 文件锁（对齐 OpenAI 官方安装器并发保护，避免与后台 auto-updater 抢锁）。
fn acquire_install_lock(lock_path: &Path) -> Result<fs::File, String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建 Codex 锁目录 {} 失败: {e}", parent.display()))?;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(lock_path)
        {
            Ok(file) => return Ok(file),
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                return Err(format!(
                    "无法获取 Codex 安装锁 {}（可能有另一安装或更新进程正在运行）: {e}",
                    lock_path.display()
                ));
            }
        }
    }
}

/// 纯 Rust 安全解压 `.tar.gz` 归档到目标暂存目录（严防路径穿越，兼容 CJK/空格路径，零外部 tar 依赖）。
pub fn extract_tar_gz_safely(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("创建解压目录 {} 失败: {e}", dest_dir.display()))?;
    let file = fs::File::open(archive_path)
        .map_err(|e| format!("打开压缩包 {} 失败: {e}", archive_path.display()))?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);
    archive.set_preserve_permissions(true);

    let entries = archive
        .entries()
        .map_err(|e| format!("读取压缩包目录失败: {e}"))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("解析压缩包条目失败: {e}"))?;
        let rel = entry
            .path()
            .map_err(|e| format!("读取压缩包条目路径失败: {e}"))?
            .into_owned();
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return Err(format!("压缩包包含非法越界路径: {}", rel.display()));
        }
        let target_path = dest_dir.join(&rel);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建父目录 {} 失败: {e}", parent.display()))?;
        }
        entry
            .unpack(&target_path)
            .map_err(|e| format!("解压 {} 失败: {e}", rel.display()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn atomic_replace_symlink(link_path: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建链接目录 {} 失败: {e}", parent.display()))?;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        link_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("link"),
        std::process::id(),
        ts
    );
    let tmp_link = link_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);
    let _ = fs::remove_file(&tmp_link);
    std::os::unix::fs::symlink(target, &tmp_link)
        .map_err(|e| format!("创建临时符号链接 {} 失败: {e}", tmp_link.display()))?;
    if let Ok(meta) = fs::symlink_metadata(link_path) {
        if meta.file_type().is_dir() {
            let _ = fs::remove_dir_all(link_path);
        }
    }
    fs::rename(&tmp_link, link_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_link);
        format!("原子更新符号链接 {} 失败: {e}", link_path.display())
    })
}

#[cfg(windows)]
fn replace_windows_junction(link_path: &Path, target_dir: &Path) -> Result<(), String> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    let mut backup_dir: Option<PathBuf> = None;
    if fs::symlink_metadata(link_path).is_ok() {
        if junction::exists(link_path).unwrap_or(false) {
            // `junction::delete` 仅清除 NTFS 重解析点，随后需 `remove_dir` 移除空壳目录才能重新创建联接
            junction::delete(link_path)
                .map_err(|e| format!("移除旧目录联接 {} 失败: {e}", link_path.display()))?;
            let _ = fs::remove_dir(link_path);
        } else {
            // 若旧路径是普通目录或文件，先重命名备份再建 Junction，失败时可回滚
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let bak = link_path.with_file_name(format!(
                "{}.bak.{ts}",
                link_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("bin")
            ));
            super::fs_ops::rename_with_retry(link_path, &bak)
                .map_err(|e| format!("备份原有路径 {} 失败: {e}", link_path.display()))?;
            backup_dir = Some(bak);
        }
    }
    if let Err(err) = junction::create(target_dir, link_path) {
        if let Some(bak) = backup_dir {
            let _ = super::fs_ops::rename_with_retry(&bak, link_path);
        }
        return Err(format!(
            "创建 Windows 目录联接 {} -> {} 失败: {err}",
            link_path.display(),
            target_dir.display()
        ));
    }
    if let Some(bak) = backup_dir {
        let _ = fs::remove_dir_all(&bak);
        let _ = fs::remove_file(&bak);
    }
    Ok(())
}

#[cfg(unix)]
fn set_unix_exec_permissions_in_codex_package(release_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for sub in ["bin", "codex-path", "codex-resources"] {
        let dir = release_dir.join(sub);
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
                    #[cfg(target_os = "macos")]
                    {
                        let _ = std::process::Command::new("/usr/bin/xattr")
                            .args(["-d", "com.apple.quarantine"])
                            .arg(&p)
                            .output();
                    }
                }
            }
        }
    }
}

/// 将官方完整包 `codex-package-<target>.tar.gz` 100% 按 OpenAI 官方 Standalone 规范原子部署：
/// - `~/.codex/packages/standalone/releases/<version>-<rust_target>/`
/// - `~/.codex/packages/standalone/current` -> `releases/<version>-<rust_target>` (Win Junction / Unix Symlink)
/// - Windows: `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin` -> `current\bin` (NTFS Junction)
/// - macOS / Linux: `~/.local/bin/codex` -> `current/bin/codex` (Symlink，macOS 同步链接 `codex-code-mode-host`)
pub fn install_codex_standalone_package(
    archive_path: &Path,
    version: &str,
    bundle_target: &str,
    home: &Path,
    local_app_data: Option<&Path>,
) -> Result<InstalledCli, String> {
    let standalone_root = preflight::codex_standalone_root(home);
    let releases_dir = standalone_root.join("releases");
    let current_link = standalone_root.join("current");
    let lock_path = standalone_root.join("install.lock");

    let _lock = acquire_install_lock(&lock_path)?;

    fs::create_dir_all(&releases_dir)
        .map_err(|e| format!("创建 Codex 版本目录 {} 失败: {e}", releases_dir.display()))?;

    // 清理异常中断遗留的 `.staging.*` 目录
    if let Ok(entries) = fs::read_dir(&releases_dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".staging.")
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    let rust_triple = rust_target_triple(bundle_target);
    let release_name = format!("{version}-{rust_triple}");
    let release_dir = releases_dir.join(&release_name);

    // 若目标版本目录尚未完整落盘，则暂存解压 -> 校验完整包 -> 原子重命名到位
    if validate_codex_package_dir(&release_dir).is_err() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let staging_dir = releases_dir.join(format!(
            ".staging.{release_name}.{}.{ts}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&staging_dir);
        extract_tar_gz_safely(archive_path, &staging_dir)?;

        #[cfg(unix)]
        {
            set_unix_exec_permissions_in_codex_package(&staging_dir);
            let top_codex = staging_dir.join("codex");
            if fs::symlink_metadata(&top_codex).is_err() {
                let _ = std::os::unix::fs::symlink("bin/codex", &top_codex);
            }
        }

        if let Err(err) = validate_codex_package_dir(&staging_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        super::fs_ops::atomic_commit_dir_with_retry(&staging_dir, &release_dir).map_err(|e| {
            format!(
                "原子提交 Codex 版本目录 {} 失败: {e}",
                release_dir.display()
            )
        })?;
    }

    // 原子更新 current 指向与系统可见入口
    #[cfg(windows)]
    {
        replace_windows_junction(&current_link, &release_dir)?;
        let visible_bin_dir = preflight::codex_visible_bin_dir(home, local_app_data);
        let current_bin = current_link.join("bin");
        replace_windows_junction(&visible_bin_dir, &current_bin)?;
        let binary_path = visible_bin_dir.join("codex.exe");
        if !binary_path.is_file() {
            return Err(format!(
                "Codex 官方入口落盘后未找到可执行文件: {}",
                binary_path.display()
            ));
        }
        Ok(InstalledCli {
            id: ComponentId::Codex,
            binary_path,
            version: version.to_owned(),
            install_method: "official_standalone",
        })
    }

    #[cfg(not(windows))]
    {
        let _ = local_app_data;
        atomic_replace_symlink(&current_link, &release_dir)?;
        let local_bin = preflight::user_local_bin_dir(home);
        fs::create_dir_all(&local_bin)
            .map_err(|e| format!("创建目录 {} 失败: {e}", local_bin.display()))?;
        let visible_codex = local_bin.join("codex");
        atomic_replace_symlink(&visible_codex, &current_link.join("bin").join("codex"))?;

        #[cfg(target_os = "macos")]
        {
            let host_src = current_link.join("bin").join("codex-code-mode-host");
            if host_src.is_file() {
                let _ = atomic_replace_symlink(
                    &local_bin.join("codex-code-mode-host"),
                    &host_src,
                );
            }
        }

        if !visible_codex.is_file() {
            return Err(format!(
                "Codex 官方符号链接落盘后未找到可执行文件: {}",
                visible_codex.display()
            ));
        }
        Ok(InstalledCli {
            id: ComponentId::Codex,
            binary_path: visible_codex,
            version: version.to_owned(),
            install_method: "official_standalone",
        })
    }
}

fn install_single_binary(
    verified_source: &Path,
    bin_dir: &Path,
    target_filename: &str,
    retired_prefix: &str,
    label: &str,
) -> Result<PathBuf, String> {
    fs::create_dir_all(bin_dir)
        .map_err(|e| format!("创建目录 {} 失败: {e}", bin_dir.display()))?;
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
            // Windows 上运行中的 .exe 无法直接覆盖，同卷重命名活动文件后原子落盘
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let retired = bin_dir.join(format!("{retired_prefix}.old.{ts}.exe"));
            if target_path.exists()
                && super::fs_ops::rename_with_retry(&target_path, &retired).is_ok()
            {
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

/// 按 Anthropic 官方原生布局安装 Claude Code：
/// - 版本二进制落盘至 `~/.local/share/claude/versions/<version>`（Windows 带 `.exe`）
/// - Unix：`~/.local/bin/claude` 原子符号链接至版本文件；Windows：`%USERPROFILE%\.local\bin\claude.exe` 原子落盘
pub fn install_claude_official_native(
    verified_source: &Path,
    version: &str,
    home: &Path,
) -> Result<InstalledCli, String> {
    let versions_dir = preflight::claude_versions_dir(home);
    let version_filename = if cfg!(windows) {
        format!("{version}.exe")
    } else {
        version.to_owned()
    };
    let versioned_path = install_single_binary(
        verified_source,
        &versions_dir,
        &version_filename,
        "claude",
        "Claude Code",
    )?;

    let local_bin = preflight::user_local_bin_dir(home);
    #[cfg(unix)]
    {
        let visible_bin = local_bin.join("claude");
        atomic_replace_symlink(&visible_bin, &versioned_path)?;
        Ok(InstalledCli {
            id: ComponentId::Claude,
            binary_path: visible_bin,
            version: version.to_owned(),
            install_method: "official_native",
        })
    }
    #[cfg(windows)]
    {
        let visible_bin = install_single_binary(
            &versioned_path,
            &local_bin,
            "claude.exe",
            "claude",
            "Claude Code",
        )?;
        Ok(InstalledCli {
            id: ComponentId::Claude,
            binary_path: visible_bin,
            version: version.to_owned(),
            install_method: "official_native",
        })
    }
}

/// 按官方标准布局安装 Antigravity CLI 到 `~/.local/bin/agy`（Windows 为 `%USERPROFILE%\.local\bin\agy.exe`）。
pub fn install_agy_official_native(
    verified_source: &Path,
    version: &str,
    home: &Path,
) -> Result<InstalledCli, String> {
    let local_bin = preflight::user_local_bin_dir(home);
    let target_path = install_single_binary(
        verified_source,
        &local_bin,
        binary_filename(ComponentId::Agy),
        "agy",
        "Antigravity CLI",
    )?;
    Ok(InstalledCli {
        id: ComponentId::Agy,
        binary_path: target_path,
        version: version.to_owned(),
        install_method: "official_native",
    })
}

/// 按 xAI 官方标准布局（对齐 `https://x.ai/cli/install.sh` 与 `install.ps1`）安装 Grok Build CLI：
/// - 主二进制原子落盘至 `~/.grok/bin/grok`（Windows 为 `%USERPROFILE%\.grok\bin\grok.exe`，支持运行中热替换）；
/// - macOS / Linux 同步在 `~/.local/bin/grok` 建立指向 `~/.grok/bin/grok` 的原子符号链接，确保只加载 `~/.local/bin` 的终端与 Orca 亦可立即发现 `grok`。
pub fn install_grok_official_native(
    verified_source: &Path,
    version: &str,
    home: &Path,
) -> Result<InstalledCli, String> {
    let grok_bin = preflight::grok_bin_dir(home);
    let target_path = install_single_binary(
        verified_source,
        &grok_bin,
        binary_filename(ComponentId::Grok),
        "grok",
        "Grok Build",
    )?;
    #[cfg(unix)]
    {
        let local_bin = preflight::user_local_bin_dir(home);
        let _ = atomic_replace_symlink(&local_bin.join("grok"), &target_path);
    }
    Ok(InstalledCli {
        id: ComponentId::Grok,
        binary_path: target_path,
        version: version.to_owned(),
        install_method: "official_native",
    })
}

/// 统一官方标准 CLI 安装入口。
pub fn install_cli_official(
    id: ComponentId,
    verified_source: &Path,
    format: &str,
    version: &str,
    bundle_target: &str,
    home: &Path,
    local_app_data: Option<&Path>,
) -> Result<InstalledCli, String> {
    match id {
        ComponentId::Codex if format.eq_ignore_ascii_case("codex_package") => {
            install_codex_standalone_package(
                verified_source,
                version,
                bundle_target,
                home,
                local_app_data,
            )
        }
        ComponentId::Claude => install_claude_official_native(verified_source, version, home),
        ComponentId::Agy => install_agy_official_native(verified_source, version, home),
        ComponentId::Grok => install_grok_official_native(verified_source, version, home),
        ComponentId::Codex => Err(
            "Codex CLI 必须使用官方完整包（codex_package），拒绝安装不完整的单文件二进制".into(),
        ),
        _ => Err(format!("组件 {} 不是 CLI 工具", id.title())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn build_mock_codex_package_tar_gz(dest: &Path, include_exec_server: bool) {
        let tar_gz = fs::File::create(dest).unwrap();
        let enc = GzEncoder::new(tar_gz, Compression::default());
        let mut builder = tar::Builder::new(enc);

        let mut add_file = |rel: &str, body: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, rel, body).unwrap();
        };

        let meta = if include_exec_server {
            r#"{"schemaVersion":1,"execServer":{"path":"bin/codex-exec-server"}}"#
        } else {
            r#"{"schemaVersion":1}"#
        };
        add_file("codex-package.json", meta.as_bytes());
        #[cfg(windows)]
        {
            add_file("bin/codex.exe", b"codex-bin");
            add_file("bin/codex-code-mode-host.exe", b"host-bin");
            add_file("codex-path/rg.exe", b"rg-bin");
            add_file("codex-resources/codex-command-runner.exe", b"runner-bin");
            add_file(
                "codex-resources/codex-windows-sandbox-setup.exe",
                b"sandbox-bin",
            );
            if include_exec_server {
                add_file("bin/codex-exec-server.exe", b"exec-server-bin");
            }
        }
        #[cfg(not(windows))]
        {
            add_file("bin/codex", b"#!/bin/sh\necho codex-cli 0.177.4\n");
            add_file("bin/codex-code-mode-host", b"host-bin");
            add_file("codex-path/rg", b"rg-bin");
            if include_exec_server {
                add_file("bin/codex-exec-server", b"exec-server-bin");
            }
            #[cfg(target_os = "linux")]
            add_file("codex-resources/bwrap", b"bwrap-bin");
        }

        let enc = builder.into_inner().unwrap();
        enc.finish().unwrap();
    }

    #[test]
    fn installs_official_codex_package_and_validates_integrity_and_atomic_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let local_app = tmp.path().join("local");
        fs::create_dir_all(&home).unwrap();
        let archive_v1 = tmp.path().join("codex-v1.tar.gz");
        build_mock_codex_package_tar_gz(&archive_v1, true);

        let target = crate::bundle::host_target();
        let installed1 = install_codex_standalone_package(
            &archive_v1,
            "0.177.4",
            &target,
            &home,
            Some(&local_app),
        )
        .unwrap();
        assert_eq!(installed1.install_method, "official_standalone");
        assert!(installed1.binary_path.is_file());
        verify_codex_binary_package_integrity(&installed1.binary_path).unwrap();

        // 升级到 0.178.0：原 0.177.4 目录与新 0.178.0 并存，current 原子切到 0.178.0
        let archive_v2 = tmp.path().join("codex-v2.tar.gz");
        build_mock_codex_package_tar_gz(&archive_v2, true);
        let installed2 = install_codex_standalone_package(
            &archive_v2,
            "0.178.0",
            &target,
            &home,
            Some(&local_app),
        )
        .unwrap();
        assert_eq!(installed2.version, "0.178.0");
        let pkg_dir = verify_codex_binary_package_integrity(&installed2.binary_path).unwrap();
        assert!(pkg_dir.to_string_lossy().contains("0.178.0"));
    }

    #[test]
    fn rejects_incomplete_bare_codex_binary_during_reuse_evaluation() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join(binary_filename(ComponentId::Codex));
        fs::write(&bare, b"bare-codex-without-package-json").unwrap();

        let decision = evaluate_cli_reuse(
            ComponentId::Codex,
            &bare,
            "codex-cli 0.177.4",
            Some("0.177.0"),
            None,
            "external_other",
        );
        assert!(matches!(decision, CliReuseDecision::NeedsInstall { .. }));
    }

    #[test]
    fn reuses_complete_codex_and_claude_when_meeting_minimum_version() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let local_app = tmp.path().join("local");
        fs::create_dir_all(&home).unwrap();
        let archive = tmp.path().join("codex.tar.gz");
        build_mock_codex_package_tar_gz(&archive, false);

        let target = crate::bundle::host_target();
        let installed = install_codex_standalone_package(
            &archive,
            "0.177.4",
            &target,
            &home,
            Some(&local_app),
        )
        .unwrap();

        let reuse = evaluate_cli_reuse(
            ComponentId::Codex,
            &installed.binary_path,
            "codex-cli 0.177.4",
            Some("0.177.0"),
            None,
            "official_standalone",
        );
        assert!(matches!(reuse, CliReuseDecision::Reuse { .. }));

        // 网关未限制版本时，完整本地包 v0.159.3 也应直接复用
        let reuse_unbounded = evaluate_cli_reuse(
            ComponentId::Codex,
            &installed.binary_path,
            "codex-cli 0.159.3",
            None,
            None,
            "official_standalone",
        );
        assert!(matches!(reuse_unbounded, CliReuseDecision::Reuse { .. }));

        // 低于网关下限时需升级
        let upgrade = evaluate_cli_reuse(
            ComponentId::Codex,
            &installed.binary_path,
            "codex-cli 0.176.9",
            Some("0.177.0"),
            None,
            "official_standalone",
        );
        assert!(matches!(upgrade, CliReuseDecision::NeedsInstall { .. }));

        // 高于网关上限时需切换至兼容版本
        let too_new = evaluate_cli_reuse(
            ComponentId::Codex,
            &installed.binary_path,
            "codex-cli 0.205.0",
            Some("0.142.0"),
            Some("0.200.0"),
            "official_standalone",
        );
        assert!(matches!(too_new, CliReuseDecision::NeedsInstall { .. }));

        let claude_src = tmp.path().join("claude-bin");
        fs::write(&claude_src, b"claude-v2").unwrap();
        let claude_inst = install_claude_official_native(&claude_src, "2.1.334", &home).unwrap();
        assert_eq!(claude_inst.install_method, "official_native");
        assert!(claude_inst.binary_path.is_file());

        // 拒绝复用 npm/PowerShell 脚本包装入口（.cmd/.bat/.ps1），强制升级为原生可执行文件
        for wrapper in ["claude.cmd", "claude.bat", "claude.ps1"] {
            let wrapper_path = tmp.path().join(wrapper);
            fs::write(&wrapper_path, b"@echo off\n").unwrap();
            let decision = evaluate_cli_reuse(
                ComponentId::Claude,
                &wrapper_path,
                "2.1.337 (Claude Code)",
                Some("2.1.334"),
                None,
                "external_npm",
            );
            assert!(
                matches!(decision, CliReuseDecision::NeedsInstall { ref reason, .. } if reason.contains("脚本包装入口")),
                "wrapper {wrapper} must not be reused: {decision:?}"
            );
        }
    }

    #[test]
    fn rejects_legacy_claude_v1_even_when_remote_constraint_is_empty_or_lower() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_bin = tmp.path().join(binary_filename(ComponentId::Claude));
        fs::write(&claude_bin, b"legacy-claude-binary").unwrap();

        assert_eq!(clamp_claude_min_version(None), "2.1.290");
        assert_eq!(clamp_claude_min_version(Some("")), "2.1.290");
        assert_eq!(clamp_claude_min_version(Some("1.0.0")), "2.1.290");
        assert_eq!(clamp_claude_min_version(Some("2.1.0")), "2.1.290");
        assert_eq!(clamp_claude_min_version(Some("2.1.126")), "2.1.290");
        assert_eq!(clamp_claude_min_version(Some("2.1.300")), "2.1.300");

        for (ver_out, expected_ver) in [
            ("1.0.103 (Claude Code)", "1.0.103"),
            ("2.1.126 (Claude Code)", "2.1.126"),
        ] {
            for min_opt in [None, Some("1.0.0"), Some("2.1.0")] {
                let dec = evaluate_cli_reuse(
                    ComponentId::Claude,
                    &claude_bin,
                    ver_out,
                    min_opt,
                    None,
                    "external_brew",
                );
                assert!(
                    matches!(dec, CliReuseDecision::NeedsInstall { ref existing_version, ref reason }
                        if existing_version.as_deref() == Some(expected_ver) && reason.contains("2.1.290")),
                    "legacy {expected_ver} must never be reused (min={min_opt:?}): {dec:?}"
                );
            }
        }

        let ok_2_1_290 = evaluate_cli_reuse(
            ComponentId::Claude,
            &claude_bin,
            "2.1.290 (Claude Code)",
            None,
            None,
            "external_brew",
        );
        assert!(matches!(ok_2_1_290, CliReuseDecision::Reuse { ref version, .. } if version == "2.1.290"));

        let rejected_by_remote = evaluate_cli_reuse(
            ComponentId::Claude,
            &claude_bin,
            "2.1.295 (Claude Code)",
            Some("2.1.300"),
            None,
            "external_brew",
        );
        assert!(
            matches!(rejected_by_remote, CliReuseDecision::NeedsInstall { ref reason, .. } if reason.contains("低于最低要求 v2.1.300"))
        );

    }

    #[test]
    fn installs_grok_official_native_and_evaluates_version_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let grok_src = tmp.path().join(binary_filename(ComponentId::Grok));
        fs::write(&grok_src, b"#!/bin/sh\necho 'grok 1.0.122 (6601fc1d2a9d)'\n").unwrap();

        let installed = install_grok_official_native(&grok_src, "1.0.122", &home).unwrap();
        assert_eq!(installed.install_method, "official_native");
        assert_eq!(installed.binary_path, home.join(".grok").join("bin").join(binary_filename(ComponentId::Grok)));
        assert!(installed.binary_path.is_file());

        #[cfg(unix)]
        {
            let link = home.join(".local").join("bin").join("grok");
            assert!(
                fs::symlink_metadata(&link)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
                "Unix 安装 Grok Build 应在 ~/.local/bin/grok 创建软链"
            );
        }

        let reuse = evaluate_cli_reuse(
            ComponentId::Grok,
            &installed.binary_path,
            "grok 1.0.122 (6601fc1d2a9d)",
            Some("1.0.122"),
            None,
            "official_native",
        );
        assert!(matches!(reuse, CliReuseDecision::Reuse { ref version, .. } if version == "1.0.122"));

        let upgrade = evaluate_cli_reuse(
            ComponentId::Grok,
            &installed.binary_path,
            "grok 1.0.110 (000000000000)",
            Some("1.0.122"),
            None,
            "official_native",
        );
        assert!(matches!(upgrade, CliReuseDecision::NeedsInstall { .. }));

        let too_new = evaluate_cli_reuse(
            ComponentId::Grok,
            &installed.binary_path,
            "grok 2.0.0 (ffffffffffff)",
            Some("1.0.122"),
            Some("1.9.0"),
            "official_native",
        );
        assert!(matches!(too_new, CliReuseDecision::NeedsInstall { .. }));
    }
}
