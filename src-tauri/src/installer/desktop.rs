use crate::bundle::ComponentId;
use semver::Version;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDesktopApp {
    pub executable: PathBuf,
    pub version: Option<Version>,
    pub raw_version: Option<String>,
    pub source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopInspection {
    /// 已检测到兼容安装（实测版本 >= minimum_version），直接复用且不降级。
    Satisfied(DetectedDesktopApp),
    /// 已检测到旧版或无法确认版本的安装，需使用内置离线包覆盖升级。
    NeedsUpgrade {
        app: DetectedDesktopApp,
        minimum: Version,
        reason: String,
    },
    /// 本机尚未安装该桌面组件。
    Missing,
}

#[derive(Debug, Clone, Default)]
pub struct UninstallRecord {
    pub display_name: String,
    pub display_version: Option<String>,
    pub publisher: Option<String>,
    pub install_location: Option<String>,
    pub display_icon: Option<String>,
    pub uninstall_string: Option<String>,
}

/// 将 Windows 4 段版本号（如 `1.4.299.0`）、带 `v` 前缀或尾部架构说明的版本字符串归一化解析为 SemVer。
pub fn parse_normalized_semver(raw: &str) -> Option<Version> {
    let token = raw
        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
        .split_whitespace()
        .next()?;
    let clean = token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token);
    if clean.is_empty() {
        return None;
    }
    // 处理形如 Antigravity CLI `1.5.23-4790387785728000` 的连字符纯数字构建号：
    // 若按 SemVer 2.0 保留 `-<digits>` 会被视作 Pre-release 导致 `1.5.23-4790... < 1.5.23` 触发无限升级循环；
    // 仅当连字符后缀完全由 ASCII 数字和 `.` 组成（不含字母，不影响 `-rc.1`/`-beta.2`）时归一化为 `+build.<suffix>`。
    if let Some((base, rest)) = clean.split_once('-') {
        let (dash_suffix, existing_build) = match rest.split_once('+') {
            Some((s, b)) => (s, Some(b)),
            None => (rest, None),
        };
        let is_numeric_build_tag = !dash_suffix.is_empty()
            && dash_suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.')
            && dash_suffix.bytes().any(|b| b.is_ascii_digit())
            && !dash_suffix.starts_with('.')
            && !dash_suffix.ends_with('.')
            && !dash_suffix.contains("..");
        if is_numeric_build_tag && Version::parse(base).is_ok() {
            let normalized = match existing_build {
                Some(extra) if !extra.is_empty() => format!("{base}+build.{dash_suffix}.{extra}"),
                _ => format!("{base}+build.{dash_suffix}"),
            };
            if let Ok(v) = Version::parse(&normalized) {
                return Some(v);
            }
        }
    }
    if let Ok(v) = Version::parse(clean) {
        return Some(v);
    }

    // 处理 Windows PE / MSI 常见的 4 段纯数字版本号 a.b.c.d
    let segs: Vec<&str> = clean.split('.').collect();
    if segs.len() == 4 && segs.iter().all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) {
        let fourth: u64 = segs[3].parse().ok()?;
        let normalized = if fourth == 0 {
            format!("{}.{}.{}", segs[0], segs[1], segs[2])
        } else {
            format!("{}.{}.{}+build.{}", segs[0], segs[1], segs[2], fourth)
        };
        return Version::parse(&normalized).ok();
    }
    None
}

/// 校验实测版本是否满足最低版本下限（无版本上限，高于内置离线包版本时保留复用）。
pub fn evaluate_version_floor(
    actual_raw: Option<&str>,
    minimum_raw: &str,
) -> Result<Version, String> {
    let minimum = parse_normalized_semver(minimum_raw)
        .ok_or_else(|| format!("清单最低版本号格式无效: {minimum_raw}"))?;
    let Some(raw) = actual_raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(format!("未能读取已装程序版本号（最低要求 v{minimum}）"));
    };
    let actual = parse_normalized_semver(raw)
        .ok_or_else(|| format!("无法解析已装版本号 '{raw}'（最低要求 v{minimum}）"))?;
    if actual.cmp_precedence(&minimum).is_lt() {
        return Err(format!("已装版本 v{actual} 低于最低要求 v{minimum}"));
    }
    Ok(actual)
}

/// 校验可执行文件名是否为真实桌面主程序（拦截安装器、卸载器与通用 Shell）。
pub fn is_valid_desktop_exe_name(id: ComponentId, filename: &str) -> bool {
    let lower = filename.trim().to_ascii_lowercase();
    if lower.contains("setup")
        || lower.contains("install")
        || lower.contains("unins")
        || matches!(lower.as_str(), "powershell.exe" | "cmd.exe" | "msiexec.exe")
    {
        return false;
    }
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match id {
        ComponentId::Ccswitch => {
            matches!(stem, "cc-switch" | "cc switch" | "apprun")
                || lower.ends_with(".appimage") && lower.contains("cc")
        }
        ComponentId::Orca => {
            matches!(stem, "orca" | "orca-ide" | "apprun")
                || lower.ends_with(".appimage") && lower.contains("orca")
        }
        _ => false,
    }
}

/// 从注册表 `DisplayIcon`（如 `"\"C:\\Program Files\\CC Switch\\CC Switch.exe\",0"`）提取可执行文件路径。
pub fn extract_exe_from_icon_spec(icon_raw: &str) -> Option<PathBuf> {
    let mut s = icon_raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((before_comma, after_comma)) = s.rsplit_once(',') {
        let idx = after_comma.trim().trim_start_matches('-');
        if !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) {
            s = before_comma.trim();
        }
    }
    let unquoted = s.trim_matches('"').trim();
    if unquoted.is_empty() {
        return None;
    }
    Some(PathBuf::from(unquoted))
}

/// 从 Windows 注册表 `UninstallString`（如 `"\"C:\\Users\\Alice\\AppData\\Local\\Programs\\orca\\Uninstall Orca.exe\" /currentuser"`）
/// 提取卸载程序可执行文件路径，便于在 `InstallLocation` 缺失时反推安装根目录。
pub fn extract_exe_from_uninstall_string(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let path = rest[..end].trim();
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(exe_idx) = lower.find(".exe") {
        let path = trimmed[..exe_idx + 4].trim();
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let first = trimmed.split_whitespace().next().unwrap_or_default().trim();
    (!first.is_empty()).then(|| PathBuf::from(first))
}

/// 判断 Windows 侧是否需要对已发现的 `Orca.exe` 无条件补查 CLI 真实版本：
/// - 只要综合 PE 与注册表后的版本为空、不可解析、低于 1.4.300，或尾段为 `.0`（如 Electron 截断的 `1.4.0`），
///   均触发补查 `resources/bin/orca.{exe,cmd}` / `bin/orca.{exe,cmd}`，防止空串或截断 `DisplayVersion` 误短路。
pub fn should_probe_windows_orca_cli_version(
    pe_version: Option<&str>,
    registry_version: Option<&str>,
) -> bool {
    let combined = select_windows_version(pe_version, registry_version);
    let Some(parsed) = combined.as_deref().and_then(parse_normalized_semver) else {
        return true;
    };
    let min_modern = Version::new(1, 4, 300);
    parsed < min_modern || parsed.patch == 0
}

/// 从 Windows `msiexec /l*v` 日志字节流中提取关键报错尾行（兼容 UTF-16LE/UTF-8 及中英文 Windows）。
pub(crate) fn extract_msi_log_error_tail(bytes: &[u8]) -> String {
    let text = if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    let tail: Vec<&str> = text
        .lines()
        .rev()
        .filter(|l| {
            let lower = l.to_ascii_lowercase();
            lower.contains("error")
                || lower.contains("return value 3")
                || lower.contains("installation failed")
                || l.contains("返回值 3")
                || l.contains("安装失败")
        })
        .take(4)
        .collect();
    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// 在 Windows 桌面检测中综合 PE 元数据版本与卸载注册表/辅源版本：
/// 部分 Electron 安装包（如 Orca 1.4.314+）会在 `Orca.exe` 的 PE 资源里保留截断的 `1.4.0`，
/// 而由 NSIS 写入注册表 `DisplayVersion` 或 `resources/bin/orca.exe --version` 提供真实发布版本。
/// 两者均能解析为合法 SemVer 时取更高版本，避免误判已安装最新版为旧版导致无限重装；
/// 仅一侧合法时采信合法侧。
pub fn select_windows_version(
    pe_version: Option<&str>,
    supplemental_version: Option<&str>,
) -> Option<String> {
    let pe_clean = pe_version.map(str::trim).filter(|s| !s.is_empty());
    let sup_clean = supplemental_version.map(str::trim).filter(|s| !s.is_empty());

    match (
        pe_clean.and_then(|s| parse_normalized_semver(s).map(|v| (s, v))),
        sup_clean.and_then(|s| parse_normalized_semver(s).map(|v| (s, v))),
    ) {
        (Some((pe_s, pe_v)), Some((sup_s, sup_v))) => {
            if sup_v.cmp_precedence(&pe_v).is_gt() {
                Some(sup_s.to_owned())
            } else {
                Some(pe_s.to_owned())
            }
        }
        (Some((pe_s, _)), None) => Some(pe_s.to_owned()),
        (None, Some((sup_s, _))) => Some(sup_s.to_owned()),
        (None, None) => pe_clean.or(sup_clean).map(str::to_owned),
    }
}

/// 纯函数：判断一条 Windows 注册表卸载记录是否匹配目标组件，并推导出候选主程序路径。
pub fn candidates_from_uninstall_record(id: ComponentId, rec: &UninstallRecord) -> Vec<PathBuf> {
    let name = rec.display_name.trim().to_ascii_lowercase();
    if name.is_empty() {
        return Vec::new();
    }

    // 关键保护：Windows SDK 自带名为 "Orca" 的 MSI 数据库表编辑器（Publisher 为 Microsoft Corporation），必须严格排除。
    if id == ComponentId::Orca
        && rec
            .publisher
            .as_deref()
            .is_some_and(|p| p.to_ascii_lowercase().contains("microsoft"))
    {
        return Vec::new();
    }

    let matched = match id {
        ComponentId::Ccswitch => {
            name == "cc switch"
                || name == "cc-switch"
                || name.starts_with("cc switch ")
                || name.starts_with("cc-switch ")
        }
        ComponentId::Orca => {
            name == "orca" || name == "orca ide" || name.starts_with("orca ")
        }
        _ => false,
    };
    if !matched {
        return Vec::new();
    }

    let mut out = Vec::new();
    if let Some(icon) = rec.display_icon.as_deref().and_then(extract_exe_from_icon_spec) {
        let basename = icon
            .to_string_lossy()
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_owned();
        if is_valid_desktop_exe_name(id, &basename) {
            out.push(icon);
        }
    }

    let mut dirs_to_probe: Vec<PathBuf> = Vec::new();
    if let Some(loc) = rec
        .install_location
        .as_deref()
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
    {
        dirs_to_probe.push(PathBuf::from(loc));
    }
    if let Some(uninst_dir) = rec
        .uninstall_string
        .as_deref()
        .and_then(extract_exe_from_uninstall_string)
        .and_then(|p| {
            let s = p.to_string_lossy();
            let sep = s.rfind(['\\', '/'])?;
            (sep > 0).then(|| PathBuf::from(&s[..sep]))
        })
    {
        if !dirs_to_probe.contains(&uninst_dir) {
            dirs_to_probe.push(uninst_dir);
        }
    }

    for dir in dirs_to_probe {
        let mut push_unique = |p: PathBuf| {
            if !out.contains(&p) {
                out.push(p);
            }
        };
        match id {
            ComponentId::Ccswitch => {
                push_unique(dir.join("CC Switch.exe"));
                push_unique(dir.join("cc-switch.exe"));
            }
            ComponentId::Orca => {
                push_unique(dir.join("Orca.exe"));
            }
            _ => {}
        }
    }

    out
}

/// 查找本机已安装的桌面组件主程序入口（兼容快速启动查找）。
pub fn detect_installed_desktop(id: ComponentId) -> Option<PathBuf> {
    detect_desktop_with_version(id).map(|app| app.executable)
}

/// 检测本机已安装桌面组件并结合 `minimum_version` 判定可直接复用还是需覆盖升级。
pub fn inspect_installed_desktop(id: ComponentId, minimum_version: &str) -> DesktopInspection {
    let Some(mut detected) = detect_desktop_with_version(id) else {
        return DesktopInspection::Missing;
    };
    let minimum = parse_normalized_semver(minimum_version)
        .unwrap_or_else(|| Version::new(0, 0, 0));

    match evaluate_version_floor(detected.raw_version.as_deref(), minimum_version) {
        Ok(ver) => {
            detected.version = Some(ver);
            DesktopInspection::Satisfied(detected)
        }
        Err(reason) => DesktopInspection::NeedsUpgrade {
            app: detected,
            minimum,
            reason,
        },
    }
}

/// 从多路径扫描结果中择优选择最高有效版本的安装实例（避免旧版副本排在前面遮蔽新版）。
pub fn select_best_detected_app(candidates: Vec<DetectedDesktopApp>) -> Option<DetectedDesktopApp> {
    candidates.into_iter().max_by(|a, b| match (&a.version, &b.version) {
        (Some(va), Some(vb)) => va.cmp_precedence(vb),
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (None, None) => std::cmp::Ordering::Equal,
    })
}

/// 温和退出目标桌面应用的后台/托盘进程（仅用于非代理接管态刷新 CC Switch 配置，或升级旧版 Orca 前解除文件锁）。
/// 返回退出后进程是否已停止。
pub async fn stop_desktop_process_gracefully(id: ComponentId) -> bool {
    if !is_desktop_process_running(id) {
        return true;
    }

    #[cfg(windows)]
    {
        let images: &[&str] = match id {
            ComponentId::Ccswitch => &["CC Switch.exe", "cc-switch.exe"],
            ComponentId::Orca => &["Orca.exe"],
            _ => return false,
        };
        // 先温和发关闭信号
        for img in images {
            let mut cmd = Command::new("taskkill.exe");
            cmd.args(["/IM", img])
                .stdin(std::process::Stdio::null());
            cmd.creation_flags(0x08000000);
            let _ = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await;
        }
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(400)).await;
            if !is_desktop_process_running(id) {
                return true;
            }
        }
        // CC Switch / Orca 默认关闭窗口会最小化到系统托盘，确认无代理接管后执行 /F 清理托盘常驻进程
        for img in images {
            let mut cmd = Command::new("taskkill.exe");
            cmd.args(["/F", "/IM", img])
                .stdin(std::process::Stdio::null());
            cmd.creation_flags(0x08000000);
            let _ = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await;
        }
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if !is_desktop_process_running(id) {
                return true;
            }
        }
        return !is_desktop_process_running(id);
    }

    #[cfg(target_os = "macos")]
    {
        let (app_name, proc_name) = match id {
            ComponentId::Ccswitch => ("CC Switch", "cc-switch"),
            ComponentId::Orca => ("Orca", "Orca"),
            _ => return false,
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("/usr/bin/osascript")
                .args(["-e", &format!("tell application \"{app_name}\" to quit")])
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await;
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if !is_desktop_process_running(id) {
                return true;
            }
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("/usr/bin/pkill")
                .args(["-TERM", "-xi", proc_name])
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await;
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if !is_desktop_process_running(id) {
                return true;
            }
        }
        return !is_desktop_process_running(id);
    }

    #[cfg(target_os = "linux")]
    {
        let pids = find_linux_desktop_pids(id);
        for pid in pids {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .output(),
            )
            .await;
        }
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if !is_desktop_process_running(id) {
                return true;
            }
        }
        return !is_desktop_process_running(id);
    }
}

/// 检测给定路径是否为 GNOME 桌面自带的 Orca 屏幕阅读器（`/usr/bin/orca` 等 Python 脚本），
/// 防止在 Ubuntu/Debian/Fedora GNOME 桌面环境误把系统无障碍读屏器当作 StablyAI Orca 工作台。
pub fn is_gnome_screen_reader_orca(path: &Path) -> bool {
    if path.to_string_lossy() == "/usr/bin/orca" {
        // 标准发行版 `/usr/bin/orca` 几乎必为 GNOME Screen Reader；除非头部明确为 ELF 且不是脚本，否则直接拦截
        if let Ok(mut f) = std::fs::File::open(path) {
            use std::io::Read;
            let mut magic = [0u8; 4];
            if f.read_exact(&mut magic).is_ok() && &magic == b"\x7fELF" {
                return false;
            }
        }
        return true;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut buf = [0u8; 2048];
    let n = f.read(&mut buf).unwrap_or(0);
    if n == 0 {
        return false;
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let lower = head.to_ascii_lowercase();
    if let Some(first_line) = lower.lines().next() {
        if first_line.starts_with("#!") && first_line.contains("python") {
            return true;
        }
    }
    lower.contains("from orca import")
        || lower.contains("import orca")
        || lower.contains("gnome screen reader")
        || lower.contains("pyatspi")
}

/// 纯函数：判断 Linux `/proc/<pid>` 进程是否为目标桌面组件（严格排除 GNOME 读屏器与安装器自身）。
pub fn match_linux_proc_entry(id: ComponentId, comm: &str, cmdline_args: &[&str]) -> bool {
    let comm_lower = comm.trim().to_ascii_lowercase();
    let joined_lower = cmdline_args
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ");

    if comm_lower.contains("matrix-setup") || joined_lower.contains("matrix-setup") {
        return false;
    }

    match id {
        ComponentId::Orca => {
            // 排除 GNOME 屏幕阅读器（python3 /usr/bin/orca）
            if joined_lower.contains("/usr/bin/orca")
                || cmdline_args
                    .first()
                    .is_some_and(|arg| arg.to_ascii_lowercase().contains("python"))
            {
                return false;
            }
            if matches!(
                comm_lower.as_str(),
                "orca" | "orca-ide" | "orca.appimage"
            ) {
                return true;
            }
            joined_lower.contains("token-matrix/apps/orca")
                || joined_lower.contains("orca.appimage")
                || joined_lower.contains("/opt/orca/")
                || joined_lower.contains("/opt/orca-ide/")
        }
        ComponentId::Ccswitch => {
            if matches!(
                comm_lower.as_str(),
                "cc-switch" | "ccswitch" | "ccswitch.appima" | "cc-switch.appim"
            ) {
                return true;
            }
            joined_lower.contains("token-matrix/apps/ccswitch")
                || joined_lower.contains("ccswitch.appimage")
                || joined_lower.contains("cc-switch.appimage")
        }
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn find_linux_desktop_pids(id: ComponentId) -> Vec<u32> {
    let my_pid = std::process::id();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let proc_dir = entry.path();
        let comm = std::fs::read_to_string(proc_dir.join("comm")).unwrap_or_default();
        let cmdline_raw = std::fs::read(proc_dir.join("cmdline")).unwrap_or_default();
        let cmdline_str = String::from_utf8_lossy(&cmdline_raw);
        let args: Vec<&str> = cmdline_str
            .split('\0')
            .filter(|s| !s.is_empty())
            .collect();
        if match_linux_proc_entry(id, &comm, &args) {
            pids.push(pid);
        }
    }
    pids
}

/// 检测目标桌面组件当前是否有正在运行的进程实例。
pub fn is_desktop_process_running(id: ComponentId) -> bool {
    #[cfg(windows)]
    {
        return windows_impl::is_process_running(id);
    }
    #[cfg(target_os = "macos")]
    {
        let proc_name = match id {
            ComponentId::Ccswitch => "cc-switch",
            ComponentId::Orca => "Orca",
            _ => return false,
        };
        return std::process::Command::new("/usr/bin/pgrep")
            .args(["-xi", proc_name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    #[cfg(target_os = "linux")]
    {
        !find_linux_desktop_pids(id).is_empty()
    }
}

fn detect_desktop_with_version(id: ComponentId) -> Option<DetectedDesktopApp> {
    #[cfg(windows)]
    {
        return windows_impl::detect_windows_desktop(id);
    }
    #[cfg(target_os = "macos")]
    {
        let mut found = Vec::new();
        for exe in platform_macos_candidates(id) {
            if !exe.is_file() {
                continue;
            }
            let raw_version = read_macos_bundle_version(&exe);
            let version = raw_version.as_deref().and_then(parse_normalized_semver);
            found.push(DetectedDesktopApp {
                executable: exe,
                version,
                raw_version,
                source: "macos_bundle",
            });
        }
        select_best_detected_app(found)
    }
    #[cfg(target_os = "linux")]
    {
        let mut found = Vec::new();
        for exe in platform_linux_candidates(id) {
            if !exe.is_file() {
                continue;
            }
            if id == ComponentId::Orca && is_gnome_screen_reader_orca(&exe) {
                continue;
            }
            let raw_version = read_linux_recorded_version(id, &exe);
            let version = raw_version.as_deref().and_then(parse_normalized_semver);
            found.push(DetectedDesktopApp {
                executable: exe,
                version,
                raw_version,
                source: "linux_app",
            });
        }
        select_best_detected_app(found)
    }
}

#[cfg(windows)]
pub(crate) fn platform_ccswitch_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(local) = dirs::data_local_dir() {
        out.push(local.join("Programs").join("CC Switch").join("CC Switch.exe"));
        out.push(local.join("Programs").join("CC Switch").join("cc-switch.exe"));
        out.push(local.join("Programs").join("cc-switch").join("cc-switch.exe"));
        out.push(local.join("CC Switch").join("CC Switch.exe"));
        out.push(local.join("CC Switch").join("cc-switch.exe"));
    }
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(env_key) {
            out.push(PathBuf::from(&pf).join("CC Switch").join("CC Switch.exe"));
            out.push(PathBuf::from(pf).join("CC Switch").join("cc-switch.exe"));
        }
    }
    out
}

#[cfg(windows)]
pub(crate) fn platform_orca_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(local) = dirs::data_local_dir() {
        out.push(local.join("Programs").join("Orca").join("Orca.exe"));
        out.push(local.join("Programs").join("orca").join("Orca.exe"));
        out.push(local.join("Orca").join("Orca.exe"));
    }
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(env_key) {
            out.push(PathBuf::from(pf).join("Orca").join("Orca.exe"));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn platform_macos_candidates(id: ComponentId) -> Vec<PathBuf> {
    let (bundle_name, bin_rel) = match id {
        ComponentId::Ccswitch => ("CC Switch.app", "Contents/MacOS/cc-switch"),
        ComponentId::Orca => ("Orca.app", "Contents/MacOS/Orca"),
        _ => return Vec::new(),
    };
    let mut out = vec![PathBuf::from("/Applications").join(bundle_name).join(bin_rel)];
    if let Some(home) = dirs::home_dir() {
        out.push(home.join("Applications").join(bundle_name).join(bin_rel));
    }
    // 支持定位用户安装在非标准自定义目录的 .app（例如 ~/Apps、/Applications/Tools 等）
    if let Ok(md) = std::process::Command::new("/usr/bin/mdfind")
        .arg(format!("kMDItemFSName == '{bundle_name}'"))
        .output()
    {
        if md.status.success() {
            for line in String::from_utf8_lossy(&md.stdout).lines() {
                let app_dir = PathBuf::from(line.trim());
                if app_dir.extension().and_then(|s| s.to_str()) == Some("app") {
                    let exe = app_dir.join(bin_rel);
                    if !out.contains(&exe) {
                        out.push(exe);
                    }
                }
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn read_macos_bundle_version(exe: &Path) -> Option<String> {
    let app_bundle = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))?;
    let plist = app_bundle.join("Contents/Info.plist");
    if !plist.is_file() {
        return None;
    }
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(&plist)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// 纯函数：列出 Linux 平台目标桌面组件的候选主程序路径（绝不包含 GNOME 屏幕阅读器 `/usr/bin/orca`）。
pub fn linux_desktop_candidates(id: ComponentId, home: Option<&Path>) -> Vec<PathBuf> {
    match id {
        ComponentId::Ccswitch => {
            let mut out = Vec::new();
            if let Some(home) = home {
                out.push(home.join(".local/share/token-matrix/apps/ccswitch-unpacked/squashfs-root/AppRun"));
                out.push(home.join(".local/share/token-matrix/apps/ccswitch/AppRun"));
                out.push(home.join(".local/share/token-matrix/apps/ccswitch.AppImage"));
                out.push(home.join(".local/share/token-matrix/apps/CC-Switch.AppImage"));
            }
            out.push(PathBuf::from("/usr/bin/cc-switch"));
            out.push(PathBuf::from("/usr/local/bin/cc-switch"));
            out
        }
        ComponentId::Orca => {
            let mut out = Vec::new();
            if let Some(home) = home {
                out.push(home.join(".local/share/token-matrix/apps/orca-unpacked/squashfs-root/AppRun"));
                out.push(home.join(".local/share/token-matrix/apps/orca/AppRun"));
                out.push(home.join(".local/share/token-matrix/apps/orca.AppImage"));
                out.push(home.join(".local/share/token-matrix/apps/Orca.AppImage"));
            }
            out.push(PathBuf::from("/opt/Orca/orca"));
            out.push(PathBuf::from("/opt/orca-ide/orca-ide"));
            out.push(PathBuf::from("/opt/orca/orca"));
            out.push(PathBuf::from("/usr/bin/orca-ide"));
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(target_os = "linux")]
fn platform_linux_candidates(id: ComponentId) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    linux_desktop_candidates(id, home.as_deref())
}

/// 纯函数：读取 Linux 桌面应用已记录版本，并在安全前提下（带 5s 超时）探测伴随 CLI 版本，
/// 避免直接对 GUI AppImage / AppRun 无超时执行 `--version` 导致拉起图形界面挂死。
pub fn read_linux_recorded_version_with_root(
    id: ComponentId,
    exe: &Path,
    apps_root: Option<&Path>,
) -> Option<String> {
    if let Some(root) = apps_root {
        if exe.starts_with(root) {
            let ver_file = root.join(format!("{}.version", id.as_str()));
            if let Ok(v) = std::fs::read_to_string(ver_file) {
                let trimmed = v.trim().to_owned();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
    }

    // Orca 解包目录或 /opt/Orca 安装目录：优先使用自带 CLI `resources/bin/orca-ide --version`
    let mut probe_bins: Vec<PathBuf> = Vec::new();
    if id == ComponentId::Orca {
        if let Some(parent) = exe.parent() {
            let bundled_cli = parent.join("resources").join("bin").join("orca-ide");
            if bundled_cli.is_file() && !is_gnome_screen_reader_orca(&bundled_cli) {
                probe_bins.push(bundled_cli);
            }
        }
    }

    // 仅对非 AppImage / AppRun 的标准 CLI / 系统二进制执行带超时 --version，防止误拉起 GUI 挂死
    let fname = exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_gui_container = fname.ends_with(".appimage") || fname == "apprun";
    if !is_gui_container && !(id == ComponentId::Orca && is_gnome_screen_reader_orca(exe)) {
        probe_bins.push(exe.to_path_buf());
    }

    for probe in probe_bins {
        let mut cmd = std::process::Command::new(&probe);
        cmd.arg("--version");
        let Some(out) = super::proc_exec::run_cli_capture_sync_with_timeout(
            cmd,
            Duration::from_secs(5),
        ) else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let line = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if let Some(ver) = line
            .split_whitespace()
            .find_map(|tok| parse_normalized_semver(tok).map(|v| v.to_string()))
        {
            return Some(ver);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_linux_recorded_version(id: ComponentId, exe: &Path) -> Option<String> {
    let apps_root = dirs::home_dir().map(|h| h.join(".local/share/token-matrix/apps"));
    read_linux_recorded_version_with_root(id, exe, apps_root.as_deref())
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
    };
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};

    #[derive(Debug, Default)]
    struct PeMetadata {
        version: Option<String>,
        company_name: Option<String>,
    }

    pub fn detect_windows_desktop(id: ComponentId) -> Option<DetectedDesktopApp> {
        // 收集所有来源（注册表卸载项 + App Paths + 标准路径）中的有效实例，按最高版本择优返回，
        // 彻底避免用户在多路径装过不同版本时旧副本遮蔽最新版。
        let mut found = Vec::new();
        for (candidate, reg_version) in scan_uninstall_registry(id) {
            if let Some(app) =
                verify_windows_candidate(id, candidate, reg_version.as_deref(), "registry")
            {
                found.push(app);
            }
        }
        for candidate in scan_app_paths_registry(id) {
            if let Some(app) = verify_windows_candidate(id, candidate, None, "app_paths") {
                found.push(app);
            }
        }

        let fallbacks = match id {
            ComponentId::Ccswitch => platform_ccswitch_candidates(),
            ComponentId::Orca => platform_orca_candidates(),
            _ => Vec::new(),
        };
        for candidate in fallbacks {
            if let Some(app) = verify_windows_candidate(id, candidate, None, "filesystem") {
                found.push(app);
            }
        }
        select_best_detected_app(found)
    }

    fn scan_app_paths_registry(id: ComponentId) -> Vec<PathBuf> {
        let exe_names: &[&str] = match id {
            ComponentId::Ccswitch => &["CC Switch.exe", "cc-switch.exe"],
            ComponentId::Orca => &["Orca.exe"],
            _ => return Vec::new(),
        };
        let mut out = Vec::new();
        for root_hkey in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let root = RegKey::predef(root_hkey);
            for exe_name in exe_names {
                let sub = format!(
                    r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe_name}"
                );
                if let Ok(key) = root.open_subkey_with_flags(&sub, KEY_READ) {
                    if let Ok(raw) = key.get_value::<String, _>("") {
                        let p = PathBuf::from(raw.trim().trim_matches('"'));
                        if p.is_file() {
                            out.push(p);
                        }
                    }
                }
            }
        }
        out
    }

    fn verify_windows_candidate(
        id: ComponentId,
        candidate: PathBuf,
        registry_version: Option<&str>,
        source: &'static str,
    ) -> Option<DetectedDesktopApp> {
        if !candidate.is_file() {
            return None;
        }
        let filename = candidate.file_name()?.to_str()?;
        if !is_valid_desktop_exe_name(id, filename) {
            return None;
        }

        let pe = read_pe_metadata(&candidate);
        // 双重拦截：若磁盘上存在 Microsoft 签发/出品的同名 Orca.exe（MSI 表编辑器），予以排除。
        if id == ComponentId::Orca
            && pe
                .company_name
                .as_deref()
                .is_some_and(|c| c.to_ascii_lowercase().contains("microsoft"))
        {
            return None;
        }

        let reg_clean = registry_version.map(str::trim).filter(|s| !s.is_empty());
        let pe_and_reg = select_windows_version(pe.version.as_deref(), reg_clean);
        let cli_version = if id == ComponentId::Orca
            && should_probe_windows_orca_cli_version(pe.version.as_deref(), reg_clean)
        {
            read_windows_orca_cli_version(&candidate)
        } else {
            None
        };
        let raw_version = select_windows_version(pe_and_reg.as_deref(), cli_version.as_deref());

        let version = raw_version.as_deref().and_then(parse_normalized_semver);
        Some(DetectedDesktopApp {
            executable: candidate,
            version,
            raw_version,
            source,
        })
    }

    fn read_windows_orca_cli_version(gui_exe: &Path) -> Option<String> {
        use std::os::windows::process::CommandExt;
        let install_root = gui_exe.parent()?;
        // 对齐 orca_plugin.rs：覆盖 resources\bin 与 bin 下的 .exe / .cmd 全部合法 CLI 入口（严禁误调 GUI Orca.exe）
        let candidates = [
            install_root.join("resources").join("bin").join("orca.exe"),
            install_root.join("resources").join("bin").join("orca.cmd"),
            install_root.join("bin").join("orca.exe"),
            install_root.join("bin").join("orca.cmd"),
        ];
        for cli in candidates {
            if !cli.is_file() {
                continue;
            }
            let is_cmd = cli
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
            let mut cmd = if is_cmd {
                let mut c = std::process::Command::new("cmd.exe");
                c.arg("/C").arg(&cli).arg("--version");
                c
            } else {
                let mut c = std::process::Command::new(&cli);
                c.arg("--version");
                c
            };
            cmd.creation_flags(0x0800_0000);
            let Some(out) = super::super::proc_exec::run_cli_capture_sync_with_timeout(
                cmd,
                Duration::from_secs(10),
            ) else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            if let Some(ver) = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .map(str::trim)
                .and_then(|line| {
                    line.split_whitespace()
                        .find(|tok| parse_normalized_semver(tok).is_some())
                        .map(str::to_owned)
                })
            {
                return Some(ver);
            }
        }
        None
    }

    pub async fn wait_if_windows_installer_running(image_names: &[&str], max_wait: Duration) {
        let deadline = std::time::Instant::now() + max_wait;
        while std::time::Instant::now() < deadline {
            if !is_any_windows_process_running(image_names) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    fn is_any_windows_process_running(targets: &[&str]) -> bool {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut found = false;
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        unsafe {
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    let nul = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                    if targets.iter().any(|t| exe_name.eq_ignore_ascii_case(t)) {
                        found = true;
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
        found
    }

    fn scan_uninstall_registry(id: ComponentId) -> Vec<(PathBuf, Option<String>)> {
        const UNINSTALL_PATHS: &[&str] = &[
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ];

        let mut results = Vec::new();
        for root_hkey in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let root = RegKey::predef(root_hkey);
            for sub_path in UNINSTALL_PATHS {
                let Ok(uninstall_key) = root.open_subkey_with_flags(sub_path, KEY_READ) else {
                    continue;
                };
                for subkey_name in uninstall_key.enum_keys().flatten() {
                    let Ok(item) = uninstall_key.open_subkey_with_flags(&subkey_name, KEY_READ) else {
                        continue;
                    };
                    let display_name: String = item.get_value("DisplayName").unwrap_or_default();
                    if display_name.trim().is_empty() {
                        continue;
                    }
                    let rec = UninstallRecord {
                        display_name,
                        display_version: item.get_value("DisplayVersion").ok(),
                        publisher: item.get_value("Publisher").ok(),
                        install_location: item.get_value("InstallLocation").ok(),
                        display_icon: item.get_value("DisplayIcon").ok(),
                        uninstall_string: item.get_value("UninstallString").ok(),
                    };
                    for path in candidates_from_uninstall_record(id, &rec) {
                        if path.is_file() {
                            results.push((path, rec.display_version.clone()));
                        }
                    }
                }
            }
        }
        results
    }

    fn read_pe_metadata(exe_path: &Path) -> PeMetadata {
        let mut wide: Vec<u16> = exe_path.as_os_str().encode_wide().collect();
        wide.push(0);

        let mut dummy_handle: u32 = 0;
        let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), &mut dummy_handle) };
        if size == 0 {
            return PeMetadata::default();
        }

        let mut buffer = vec![0u8; size as usize];
        let ok = unsafe {
            GetFileVersionInfoW(wide.as_ptr(), 0, size, buffer.as_mut_ptr().cast::<c_void>())
        };
        if ok == 0 {
            return PeMetadata::default();
        }

        let mut lang_pairs: Vec<(u16, u16)> = Vec::new();
        if let Some((ptr, byte_len)) = query_ver_block(&buffer, r"\VarFileInfo\Translation") {
            let count = (byte_len as usize) / 4;
            let words = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), count * 2) };
            for pair in words.chunks_exact(2) {
                lang_pairs.push((pair[0], pair[1]));
            }
        }
        for fallback in [(0x0409, 0x04B0), (0x0409, 0x04E4), (0x0000, 0x04B0)] {
            if !lang_pairs.contains(&fallback) {
                lang_pairs.push(fallback);
            }
        }

        let company_name = query_pe_string(&buffer, &lang_pairs, "CompanyName");
        let str_product_ver = query_pe_string(&buffer, &lang_pairs, "ProductVersion")
            .or_else(|| query_pe_string(&buffer, &lang_pairs, "FileVersion"));

        let fixed_ver = query_ver_block(&buffer, r"\").and_then(|(ptr, len)| {
            if (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
                return None;
            }
            let info = unsafe { ptr.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
            if info.dwSignature != 0xFEEF_04BD {
                return None;
            }
            let (ms, ls) = if info.dwProductVersionMS != 0 || info.dwProductVersionLS != 0 {
                (info.dwProductVersionMS, info.dwProductVersionLS)
            } else if info.dwFileVersionMS != 0 || info.dwFileVersionLS != 0 {
                (info.dwFileVersionMS, info.dwFileVersionLS)
            } else {
                return None;
            };
            let major = (ms >> 16) & 0xFFFF;
            let minor = ms & 0xFFFF;
            let patch = (ls >> 16) & 0xFFFF;
            let build = ls & 0xFFFF;
            Some(if build == 0 {
                format!("{major}.{minor}.{patch}")
            } else {
                format!("{major}.{minor}.{patch}.{build}")
            })
        });

        let version = str_product_ver
            .filter(|v| parse_normalized_semver(v).is_some())
            .or(fixed_ver);

        PeMetadata {
            version,
            company_name,
        }
    }

    fn query_ver_block(buffer: &[u8], sub_block: &str) -> Option<(*const c_void, u32)> {
        let mut wide: Vec<u16> = sub_block.encode_utf16().collect();
        wide.push(0);
        let mut ptr: *mut c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        let ok = unsafe {
            VerQueryValueW(
                buffer.as_ptr().cast::<c_void>(),
                wide.as_ptr(),
                &mut ptr,
                &mut len,
            )
        };
        if ok != 0 && !ptr.is_null() && len > 0 {
            Some((ptr.cast_const(), len))
        } else {
            None
        }
    }

    fn query_pe_string(buffer: &[u8], langs: &[(u16, u16)], field: &str) -> Option<String> {
        for &(lang, cp) in langs {
            let path = format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{field}");
            if let Some((ptr, cch)) = query_ver_block(buffer, &path) {
                let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), cch as usize) };
                let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                let text = String::from_utf16_lossy(&slice[..nul_pos]).trim().to_owned();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    pub fn is_process_running(id: ComponentId) -> bool {
        let targets: &[&str] = match id {
            ComponentId::Ccswitch => &["cc-switch.exe", "cc switch.exe"],
            ComponentId::Orca => &["orca.exe"],
            _ => return false,
        };

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut found = false;
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        unsafe {
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    let nul = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                    if targets.iter().any(|t| exe_name.eq_ignore_ascii_case(t)) {
                        found = true;
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
        found
    }

    /// 探测并等待 Windows Installer 全局执行互斥锁 (`Global\_MSIExecute`)，避免后台系统更新占用直接抛 1618。
    pub async fn wait_for_msi_execute_mutex() {
        let name: Vec<u16> = "Global\\_MSIExecute\0".encode_utf16().collect();
        for delay_secs in [1u64, 2, 4, 8, 10, 10, 10] {
            let busy = unsafe {
                let handle = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
                if handle.is_null() {
                    // 互斥体尚未创建，说明没有任何 MSI 正在执行
                    false
                } else {
                    let wait_res = WaitForSingleObject(handle, 0);
                    if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_ABANDONED {
                        let _ = ReleaseMutex(handle);
                        let _ = CloseHandle(handle);
                        false
                    } else {
                        let _ = CloseHandle(handle);
                        true
                    }
                }
            };
            if !busy {
                return;
            }
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        }
    }
}

/// 安装器退出（或边界超时）后等待注册表 `Uninstall` 项与 `resources/bin/orca.*` 落盘收敛（最长 15s）。
async fn wait_for_desktop_inspection_settle(
    id: ComponentId,
    minimum_version: &str,
    max_wait: Duration,
) -> DesktopInspection {
    let deadline = std::time::Instant::now() + max_wait;
    let mut last = inspect_installed_desktop(id, minimum_version);
    while !matches!(last, DesktopInspection::Satisfied(_))
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
        last = inspect_installed_desktop(id, minimum_version);
    }
    last
}

/// 确定性静默安装或覆盖升级桌面应用，成功后复验实测版本不低于 `minimum_version` 并返回应用信息。
pub async fn install_desktop_artifact(
    id: ComponentId,
    artifact_path: &Path,
    format: &str,
    bundled_version: &str,
    minimum_version: &str,
) -> Result<DetectedDesktopApp, String> {
    let mut nsis_timed_out = false;
    match format {
        "msi" => install_windows_msi(id, artifact_path).await?,
        "nsis" | "exe" => {
            if let Err(err) = install_windows_nsis(id, artifact_path).await {
                if err.contains("执行超时") {
                    // 即使 NSIS 触及超时上限，仍进入版本收敛复验：若磁盘/注册表已真实落盘达标则直接判成功
                    nsis_timed_out = true;
                } else {
                    return Err(err);
                }
            }
        }
        "dmg" => install_macos_dmg(id, artifact_path).await?,
        "appimage" => {
            let exe = install_linux_appimage(id, artifact_path, bundled_version).await?;
            let ver = parse_normalized_semver(bundled_version);
            return Ok(DetectedDesktopApp {
                executable: exe,
                version: ver,
                raw_version: Some(bundled_version.to_owned()),
                source: "linux_app",
            });
        }
        other => return Err(format!("不支持的桌面制品格式: {other}")),
    }

    let settle_window = if cfg!(windows) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(3)
    };
    match wait_for_desktop_inspection_settle(id, minimum_version, settle_window).await {
        DesktopInspection::Satisfied(app) => Ok(app),
        DesktopInspection::NeedsUpgrade { reason, .. } => {
            if nsis_timed_out {
                Err(format!("{} 安装器执行超时（复验未达标: {reason}）", id.title()))
            } else {
                Err(format!(
                    "{} 覆盖升级命令已执行，但版本复验未达标: {reason}",
                    id.title()
                ))
            }
        }
        DesktopInspection::Missing => {
            if nsis_timed_out {
                Err(format!("{} 安装器执行超时", id.title()))
            } else {
                Err(format!(
                    "{} 静默安装命令已退出，但在注册表及标准应用目录未检测到有效主程序",
                    id.title()
                ))
            }
        }
    }
}

async fn install_windows_msi(id: ComponentId, msi_path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    windows_impl::wait_for_msi_execute_mutex().await;

    // 将已校验 SHA-256 的 MSI 暂存到无 `\\?\` 前缀、无特殊字符的标准系统临时目录，
    // 确保 `NT AUTHORITY\SYSTEM` 身份的 Windows Installer 服务可无障碍打开（彻底避免 1619）。
    let staging_dir = tempfile::Builder::new()
        .prefix("tm-msi-")
        .tempdir()
        .map_err(|e| format!("创建 MSI 临时目录失败: {e}"))?;
    let staged_msi = crate::bundle::strip_windows_verbatim_prefix(
        &staging_dir.path().join(format!("{}.msi", id.as_str())),
    );
    let msi_log = crate::bundle::strip_windows_verbatim_prefix(
        &staging_dir.path().join("msi-install.log"),
    );
    std::fs::copy(msi_path, &staged_msi)
        .map_err(|e| format!("准备 {} MSI 安装包失败 ({}): {e}", id.title(), msi_path.display()))?;

    // 最多重试 4 次以自动消化 Windows Installer 1618（后台其它 MSI 占用互斥体）错误。
    for attempt in 1..=4 {
        let mut cmd = Command::new("msiexec.exe");
        cmd.arg("/i")
            .arg(&staged_msi)
            .args(["/qn", "/norestart", "/l*v"])
            .arg(&msi_log);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);

        let status = match super::proc_exec::run_silent_installer(
            cmd,
            Duration::from_secs(180),
            &format!("{} MSI", id.title()),
        )
        .await
        {
            Ok(st) => st,
            Err(super::proc_exec::InstallerExecError::Timeout(_)) => {
                return Err(format!("{} MSI 静默安装超时", id.title()));
            }
            Err(super::proc_exec::InstallerExecError::SpawnFailed(e))
            | Err(super::proc_exec::InstallerExecError::WaitFailed(e)) => return Err(e),
        };

        if status.success() || status.code() == Some(3010) {
            return Ok(());
        }
        if status.code() == Some(1618) && attempt < 4 {
            tokio::time::sleep(Duration::from_secs(4 * attempt)).await;
            continue;
        }
        let detail = std::fs::read(&msi_log)
            .ok()
            .map(|bytes| extract_msi_log_error_tail(&bytes))
            .unwrap_or_default();
        return Err(format!(
            "{} MSI 安装失败，退出码 {:?}: {}",
            id.title(),
            status.code(),
            detail
        ));
    }
    Err(format!("{} MSI 服务繁忙 (1618)，等待超时", id.title()))
}

async fn install_windows_nsis(id: ComponentId, exe_path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    if id == ComponentId::Orca {
        windows_impl::wait_if_windows_installer_running(
            &["orca-windows-setup.exe", "orca-setup.exe", "orca-windows-setup-arm64.exe"],
            Duration::from_secs(30),
        )
        .await;
    }

    let clean_exe = crate::bundle::strip_windows_verbatim_prefix(exe_path);
    let mut cmd = Command::new(&clean_exe);
    cmd.arg("/S");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let status = match super::proc_exec::run_silent_installer(
        cmd,
        Duration::from_secs(240),
        &format!("{} 安装器", id.title()),
    )
    .await
    {
        Ok(st) => st,
        Err(super::proc_exec::InstallerExecError::Timeout(_)) => {
            return Err(format!("{} 安装器执行超时", id.title()));
        }
        Err(super::proc_exec::InstallerExecError::SpawnFailed(e))
        | Err(super::proc_exec::InstallerExecError::WaitFailed(e)) => return Err(e),
    };

    if !status.success() {
        return Err(format!(
            "{} 静默安装退出码异常: {:?}",
            id.title(),
            status.code()
        ));
    }
    Ok(())
}

async fn install_macos_dmg(id: ComponentId, dmg_path: &Path) -> Result<(), String> {
    let mount_dir = tempfile::tempdir().map_err(|e| format!("创建临时挂载点失败: {e}"))?;
    let attach = Command::new("/usr/bin/hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(mount_dir.path())
        .arg(dmg_path)
        .output()
        .await
        .map_err(|e| format!("调用 hdiutil 失败: {e}"))?;
    if !attach.status.success() {
        return Err(format!(
            "挂载 {} DMG 失败: {}",
            id.title(),
            String::from_utf8_lossy(&attach.stderr).trim()
        ));
    }

    let result = async {
        let mut entries = std::fs::read_dir(mount_dir.path())
            .map_err(|e| format!("读取 DMG 内容失败: {e}"))?;
        let app_bundle = entries
            .find_map(|entry| {
                let p = entry.ok()?.path();
                (p.extension().and_then(|s| s.to_str()) == Some("app")).then_some(p)
            })
            .ok_or_else(|| format!("{} DMG 中未找到 .app 应用包", id.title()))?;

        let app_name = app_bundle.file_name().unwrap();
        let sys_apps = PathBuf::from("/Applications");
        let dest_dir = if std::fs::metadata(&sys_apps)
            .map(|m| !m.permissions().readonly())
            .unwrap_or(false)
            && Command::new("/usr/bin/test")
                .arg("-w")
                .arg(&sys_apps)
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false)
        {
            sys_apps
        } else {
            let user_apps = dirs::home_dir()
                .ok_or_else(|| "无法定位用户主目录".to_string())?
                .join("Applications");
            std::fs::create_dir_all(&user_apps)
                .map_err(|e| format!("创建 ~/Applications 失败: {e}"))?;
            user_apps
        };

        let dest_app = dest_dir.join(app_name);
        let _ = std::fs::remove_dir_all(&dest_app);
        let ditto = Command::new("/usr/bin/ditto")
            .arg(&app_bundle)
            .arg(&dest_app)
            .output()
            .await
            .map_err(|e| format!("复制 .app 失败: {e}"))?;
        if !ditto.status.success() {
            return Err(format!(
                "安装 {} 到 {} 失败: {}",
                id.title(),
                dest_app.display(),
                String::from_utf8_lossy(&ditto.stderr).trim()
            ));
        }

        let _ = Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&dest_app)
            .output()
            .await;
        Ok(())
    }
    .await;

    let _ = Command::new("/usr/bin/hdiutil")
        .args(["detach", "-force"])
        .arg(mount_dir.path())
        .output()
        .await;

    result
}

/// 为 Linux 桌面用户生成标准 XDG `.desktop` 启动器（GNOME / KDE / XFCE 应用菜单可见）。
pub fn write_linux_desktop_entry(
    home: &Path,
    id: ComponentId,
    executable: &Path,
    icon_path: Option<&Path>,
) -> Result<PathBuf, String> {
    let apps_dir = home.join(".local/share/applications");
    std::fs::create_dir_all(&apps_dir)
        .map_err(|e| format!("创建桌面启动器目录 {} 失败: {e}", apps_dir.display()))?;
    let desktop_file = apps_dir.join(format!("token-matrix-{}.desktop", id.as_str()));
    let escaped_exec = executable
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let comment = match id {
        ComponentId::Orca => "Orca AI Coding Workbench (Token Matrix)",
        ComponentId::Ccswitch => "CC Switch AI Configuration Manager (Token Matrix)",
        _ => "Token Matrix Desktop Application",
    };
    let mut lines = vec![
        "[Desktop Entry]".to_owned(),
        "Version=1.0".to_owned(),
        "Type=Application".to_owned(),
        format!("Name={}", id.title()),
        format!("Comment={comment}"),
        format!("Exec=\"{escaped_exec}\" %U"),
        "Terminal=false".to_owned(),
        "Categories=Development;Utility;".to_owned(),
    ];
    if let Some(icon) = icon_path {
        if icon.is_file() {
            lines.push(format!("Icon={}", icon.display()));
        }
    }
    let content = format!("{}\n", lines.join("\n"));
    super::fs_ops::atomic_write_bytes(
        &desktop_file,
        content.as_bytes(),
        super::fs_ops::WriteOptions::preserve_or_default(0o644),
    )
    .map_err(|e| format!("写入 Linux 桌面启动器 {} 失败: {e}", desktop_file.display()))?;
    Ok(desktop_file)
}

fn find_extracted_appimage_icon(squashfs_root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(squashfs_root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("svg"))
        {
            return Some(p);
        }
    }
    let dir_icon = squashfs_root.join(".DirIcon");
    if dir_icon.is_file() {
        return Some(dir_icon);
    }
    None
}

fn linux_fuse2_usable() -> bool {
    let has_libfuse2 = [
        "/lib/x86_64-linux-gnu/libfuse.so.2",
        "/usr/lib/x86_64-linux-gnu/libfuse.so.2",
        "/lib/aarch64-linux-gnu/libfuse.so.2",
        "/usr/lib/aarch64-linux-gnu/libfuse.so.2",
        "/usr/lib64/libfuse.so.2",
        "/usr/lib/libfuse.so.2",
    ]
    .iter()
    .any(|p| Path::new(p).exists());
    if !has_libfuse2 {
        return false;
    }
    std::fs::OpenOptions::new().read(true).open("/dev/fuse").is_ok()
}

async fn install_linux_appimage(
    id: ComponentId,
    src_path: &Path,
    bundled_version: &str,
) -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    let apps_root = home.join(".local/share/token-matrix/apps");
    std::fs::create_dir_all(&apps_root)
        .map_err(|e| format!("创建应用目录 {} 失败: {e}", apps_root.display()))?;

    // 原子暂存并替换 AppImage，避免中断留下损坏文件
    let dest_image = apps_root.join(format!("{}.AppImage", id.as_str()));
    let staged_image = apps_root.join(format!(".{}.AppImage.tmp.{}", id.as_str(), std::process::id()));
    let _ = std::fs::remove_file(&staged_image);
    std::fs::copy(src_path, &staged_image)
        .map_err(|e| format!("复制 AppImage 失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_image, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置 AppImage 执行权限失败: {e}"))?;
    }
    super::fs_ops::rename_with_retry(&staged_image, &dest_image)
        .map_err(|e| format!("原子落盘 AppImage 失败: {e}"))?;

    let extract_parent = apps_root.join(format!("{}-unpacked", id.as_str()));
    let ver_file = apps_root.join(format!("{}.version", id.as_str()));

    // Ubuntu 22.04/24.04 与多数容器默认不含 libfuse.so.2 或无 /dev/fuse 权限；
    // 仅当 libfuse.so.2 与 /dev/fuse 均可用时直跑 AppImage，并清理旧解包目录防版本遮蔽。
    if linux_fuse2_usable() {
        let _ = std::fs::remove_dir_all(&extract_parent);
        let _ = super::fs_ops::atomic_write_bytes(
            &ver_file,
            format!("{bundled_version}\n").as_bytes(),
            super::fs_ops::WriteOptions::preserve_or_default(0o644),
        );
        let _ = write_linux_desktop_entry(&home, id, &dest_image, None);
        return Ok(dest_image);
    }

    // 无 FUSE2 时在同目录临时暂存静态解包，成功后原子替换 `{id}-unpacked`
    let staging_extract = apps_root.join(format!(
        ".{}-unpacked.staging.{}",
        id.as_str(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&staging_extract);
    std::fs::create_dir_all(&staging_extract)
        .map_err(|e| format!("创建解包暂存目录失败: {e}"))?;
    let out = Command::new(&dest_image)
        .arg("--appimage-extract")
        .current_dir(&staging_extract)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&staging_extract);
            format!("解包 AppImage 失败: {e}")
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let _ = std::fs::remove_dir_all(&staging_extract);
        return Err(format!(
            "AppImage 免 FUSE 解包失败 ({:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    let staged_root = staging_extract.join("squashfs-root");
    let staged_apprun = staged_root.join("AppRun");
    if !staged_apprun.is_file() {
        let _ = std::fs::remove_dir_all(&staging_extract);
        return Err("AppImage 解包产物缺少 AppRun 入口".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged_apprun, std::fs::Permissions::from_mode(0o755));
        let staged_orca_cli = staged_root.join("resources").join("bin").join("orca-ide");
        if staged_orca_cli.is_file() {
            let _ =
                std::fs::set_permissions(&staged_orca_cli, std::fs::Permissions::from_mode(0o755));
        }
    }

    super::fs_ops::atomic_commit_dir_with_retry(&staging_extract, &extract_parent)
        .map_err(|e| format!("原子提交 AppImage 解包目录失败: {e}"))?;

    let final_root = extract_parent.join("squashfs-root");
    let final_apprun = final_root.join("AppRun");
    let _ = super::fs_ops::atomic_write_bytes(
        &ver_file,
        format!("{bundled_version}\n").as_bytes(),
        super::fs_ops::WriteOptions::preserve_or_default(0o644),
    );

    // 若为 Orca 且解包目录包含官方 Linux CLI `resources/bin/orca-ide`，同步软链到 `~/.local/bin/orca-ide`
    // 便于终端直接调用以及 Orca 钱包插件立即发现 CLI（绝不抢占 GNOME `/usr/bin/orca`）
    #[cfg(unix)]
    if id == ComponentId::Orca {
        let bundled_cli = final_root.join("resources").join("bin").join("orca-ide");
        if bundled_cli.is_file() {
            let local_bin = super::preflight::user_local_bin_dir(&home);
            if std::fs::create_dir_all(&local_bin).is_ok() {
                let link_path = local_bin.join("orca-ide");
                let can_update_link = match std::fs::symlink_metadata(&link_path) {
                    Err(_) => true,
                    Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(&link_path)
                        .map(|t| t.starts_with(&apps_root))
                        .unwrap_or(false),
                    Ok(_) => false,
                };
                if can_update_link {
                    let _ = std::fs::remove_file(&link_path);
                    let _ = std::os::unix::fs::symlink(&bundled_cli, &link_path);
                }
            }
        }
    }

    let icon = find_extracted_appimage_icon(&final_root);
    let _ = write_linux_desktop_entry(&home, id, &final_apprun, icon.as_deref());

    Ok(final_apprun)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_four_part_versions_and_enforces_minimum_floor() {
        assert_eq!(
            parse_normalized_semver("v1.4.299.0"),
            Some(Version::new(1, 4, 299))
        );
        assert!(evaluate_version_floor(Some("4.0.51.0"), "4.0.50").is_ok());
        assert!(evaluate_version_floor(Some("4.0.50"), "4.0.50").is_ok());
        assert!(evaluate_version_floor(Some("20.1.0"), "1.4.298").is_ok());
        assert!(evaluate_version_floor(Some("4.0.49"), "4.0.50").is_err());
        assert!(evaluate_version_floor(Some("4.0.50-rc.1"), "4.0.50").is_err());
        assert!(evaluate_version_floor(Some("1.5.23-4790387785728000"), "1.5.23").is_ok());
        assert!(evaluate_version_floor(Some("1.5.22-4790387785728000"), "1.5.23").is_err());
        assert!(evaluate_version_floor(None, "1.4.298").is_err());
    }

    #[test]
    fn parses_registry_uninstall_records_and_rejects_microsoft_msi_orca_and_installers() {
        // 1. 排除 Microsoft Windows SDK 自带的 Orca MSI 编辑器
        let ms_orca = UninstallRecord {
            display_name: "Orca".into(),
            publisher: Some("Microsoft Corporation".into()),
            install_location: Some(r"C:\Program Files (x86)\Orca".into()),
            display_icon: Some(r#""C:\Program Files (x86)\Orca\Orca.exe",0"#.into()),
            display_version: Some("5.0.10011.0".into()),
            ..Default::default()
        };
        assert!(candidates_from_uninstall_record(ComponentId::Orca, &ms_orca).is_empty());

        // 2. 正常识别 Stably Orca 及带图标索引的 DisplayIcon
        let stably_orca = UninstallRecord {
            display_name: "Orca 1.4.299".into(),
            publisher: Some("Stably AI".into()),
            install_location: Some(r"C:\Users\Alice\AppData\Local\Programs\Orca".into()),
            display_icon: Some(r#""C:\Users\Alice\AppData\Local\Programs\Orca\Orca.exe",0"#.into()),
            display_version: Some("1.4.299".into()),
            ..Default::default()
        };
        let orca_paths = candidates_from_uninstall_record(ComponentId::Orca, &stably_orca);
        assert_eq!(
            orca_paths[0],
            PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Orca\Orca.exe")
        );

        // 2b. electron-builder NSIS 仅写 UninstallString 且 DisplayIcon 指向卸载器时仍可反推 Orca.exe
        let nsis_only_uninst = UninstallRecord {
            display_name: "Orca 1.4.314".into(),
            publisher: Some("stablyai".into()),
            install_location: None,
            display_icon: Some(r#""C:\Users\Alice\AppData\Local\Programs\orca\Uninstall Orca.exe",0"#.into()),
            uninstall_string: Some(r#""C:\Users\Alice\AppData\Local\Programs\orca\Uninstall Orca.exe" /currentuser"#.into()),
            display_version: Some("1.4.314".into()),
        };
        let nsis_paths = candidates_from_uninstall_record(ComponentId::Orca, &nsis_only_uninst);
        assert_eq!(
            nsis_paths,
            vec![PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\orca").join("Orca.exe")]
        );

        // 3. 拦截 DisplayIcon 指向卸载器 unins000.exe 或安装器 orca-windows-setup.exe 的记录
        assert!(!is_valid_desktop_exe_name(
            ComponentId::Orca,
            "orca-windows-setup.exe"
        ));
        assert!(!is_valid_desktop_exe_name(
            ComponentId::Ccswitch,
            "unins000.exe"
        ));
        assert!(is_valid_desktop_exe_name(
            ComponentId::Ccswitch,
            "CC Switch.exe"
        ));
        assert!(is_valid_desktop_exe_name(
            ComponentId::Ccswitch,
            "cc-switch.exe"
        ));
    }

    #[test]
    fn select_best_detected_app_picks_highest_semver_across_multiple_paths() {
        let old_app = DetectedDesktopApp {
            executable: PathBuf::from("/Users/demo/Applications/Orca.app/Contents/MacOS/Orca"),
            version: Some(Version::new(1, 3, 20)),
            raw_version: Some("1.3.20".into()),
            source: "macos_bundle",
        };
        let new_app = DetectedDesktopApp {
            executable: PathBuf::from("/Applications/Orca.app/Contents/MacOS/Orca"),
            version: Some(Version::new(1, 5, 10)),
            raw_version: Some("1.5.10".into()),
            source: "macos_bundle",
        };
        let unknown_app = DetectedDesktopApp {
            executable: PathBuf::from("/opt/orca/Orca"),
            version: None,
            raw_version: None,
            source: "filesystem",
        };
        let best = select_best_detected_app(vec![old_app, unknown_app, new_app]).unwrap();
        assert_eq!(best.version, Some(Version::new(1, 5, 10)));
        assert_eq!(
            best.executable,
            PathBuf::from("/Applications/Orca.app/Contents/MacOS/Orca")
        );
    }

    #[test]
    fn select_windows_version_prefers_higher_semver_when_pe_version_is_truncated() {
        // Orca 1.4.314+ PE ProductVersion 为 1.4.0，注册表 DisplayVersion / CLI 为 1.4.314
        assert_eq!(
            select_windows_version(Some("1.4.0"), Some("1.4.314")).as_deref(),
            Some("1.4.314")
        );
        // 便携或就地覆盖的新 PE 高于旧注册表时仍采信 PE
        assert_eq!(
            select_windows_version(Some("1.5.0"), Some("1.4.314")).as_deref(),
            Some("1.5.0")
        );
        // 真正旧版本（1.4.299）仍如实返回以触发升级
        assert_eq!(
            select_windows_version(Some("1.4.299"), Some("1.4.299")).as_deref(),
            Some("1.4.299")
        );
        assert_eq!(
            select_windows_version(None, Some("1.4.314")).as_deref(),
            Some("1.4.314")
        );
        assert_eq!(
            select_windows_version(Some("1.4.0"), None).as_deref(),
            Some("1.4.0")
        );
    }

    #[test]
    fn windows_orca_cli_probe_triggers_on_empty_truncated_or_low_versions() {
        assert!(should_probe_windows_orca_cli_version(Some("1.4.0"), None));
        assert!(should_probe_windows_orca_cli_version(Some("1.4.0"), Some("")));
        assert!(should_probe_windows_orca_cli_version(Some("1.4.0"), Some("1.4.0")));
        assert!(should_probe_windows_orca_cli_version(Some("1.4.299"), Some("1.4.299")));
        assert!(should_probe_windows_orca_cli_version(None, None));
        // 注册表已明确给出 >= 1.4.300 且非 .0 截断版时无需额外启动子进程
        assert!(!should_probe_windows_orca_cli_version(Some("1.4.0"), Some("1.4.314")));
    }

    #[test]
    fn extract_msi_log_error_tail_supports_chinese_and_utf16le_logs() {
        let zh_log = "MSI (s) (12:34): 正在执行操作\nMSI (s) (12:34): 操作结束 12:00:01: InstallFinalize。返回值 3。\n";
        let mut utf16 = vec![0xFFu8, 0xFEu8];
        for unit in zh_log.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let tail = extract_msi_log_error_tail(&utf16);
        assert!(tail.contains("返回值 3"), "unexpected zh msi tail: {tail}");
    }

    #[test]
    fn linux_orca_candidates_never_include_gnome_screen_reader_and_filter_python_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let cands = linux_desktop_candidates(ComponentId::Orca, Some(tmp.path()));
        assert!(
            !cands.iter().any(|p| p == Path::new("/usr/bin/orca")),
            "Linux Orca 候选路径绝不能包含 GNOME 读屏器 /usr/bin/orca"
        );
        assert!(cands.iter().any(|p| p == Path::new("/usr/bin/orca-ide")));
        assert!(cands.iter().any(|p| p.ends_with("orca-unpacked/squashfs-root/AppRun")));

        let gnome_script = tmp.path().join("fake-gnome-orca");
        std::fs::write(
            &gnome_script,
            "#!/usr/bin/python3\nfrom orca import orca\norca.main()\n",
        )
        .unwrap();
        assert!(is_gnome_screen_reader_orca(&gnome_script));

        let real_elf = tmp.path().join("fake-stably-orca");
        std::fs::write(&real_elf, b"\x7fELF\x02\x01\x01\x00stablyai-orca-binary").unwrap();
        assert!(!is_gnome_screen_reader_orca(&real_elf));
    }

    #[test]
    fn linux_proc_matcher_ignores_gnome_screen_reader_and_installer_self() {
        assert!(!match_linux_proc_entry(
            ComponentId::Orca,
            "orca",
            &["/usr/bin/python3", "/usr/bin/orca"]
        ));
        assert!(!match_linux_proc_entry(
            ComponentId::Orca,
            "matrix-setup",
            &["/usr/bin/matrix-setup"]
        ));
        assert!(match_linux_proc_entry(
            ComponentId::Orca,
            "orca",
            &["/home/demo/.local/share/token-matrix/apps/orca-unpacked/squashfs-root/orca"]
        ));
        assert!(match_linux_proc_entry(
            ComponentId::Ccswitch,
            "cc-switch",
            &["/home/demo/.local/share/token-matrix/apps/ccswitch-unpacked/squashfs-root/usr/bin/cc-switch"]
        ));
    }

    #[test]
    fn linux_version_reader_prefers_recorded_file_and_skips_raw_appimage_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let apps_root = tmp.path().join(".local/share/token-matrix/apps");
        std::fs::create_dir_all(&apps_root).unwrap();
        let appimage = apps_root.join("orca.AppImage");
        std::fs::write(&appimage, b"dummy").unwrap();
        std::fs::write(apps_root.join("orca.version"), "1.4.314\n").unwrap();

        assert_eq!(
            read_linux_recorded_version_with_root(
                ComponentId::Orca,
                &appimage,
                Some(&apps_root)
            )
            .as_deref(),
            Some("1.4.314")
        );

        // 无 .version 记录时，绝不盲目执行 .AppImage 文件（避免卡死或拉起 GUI）
        let orphan = tmp.path().join("other.AppImage");
        std::fs::write(&orphan, b"not-exec").unwrap();
        assert_eq!(
            read_linux_recorded_version_with_root(ComponentId::Orca, &orphan, Some(&apps_root)),
            None
        );
    }

    #[test]
    fn write_linux_desktop_entry_creates_valid_xdg_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp
            .path()
            .join(".local/share/token-matrix/apps/orca-unpacked/squashfs-root/AppRun");
        let icon = tmp.path().join("orca.png");
        std::fs::write(&icon, b"png").unwrap();

        let desktop =
            write_linux_desktop_entry(tmp.path(), ComponentId::Orca, &exe, Some(&icon)).unwrap();
        assert!(desktop.is_file());
        let text = std::fs::read_to_string(&desktop).unwrap();
        let escaped_exe = exe.display().to_string().replace('\\', "\\\\");
        assert!(text.contains("[Desktop Entry]"));
        assert!(text.contains("Name=Orca"));
        assert!(text.contains(&format!("Exec=\"{escaped_exe}\" %U")));
        assert!(text.contains(&format!("Icon={}", icon.display())));
    }
}
