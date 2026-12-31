//! 安装器打开后自动版本检查、后台静默在线下载校验与无向导原地升级模块
//!
//! 职责：
//! 1. 启动时异步查询 C 端官网 `GET /api/downloads` 获取当前后台生效的安装器版本、摘要与平台直链；
//!    （国内网络若本机存在异常系统代理自动切换直连重试；仅在官网接口不可达时回退至 GitHub Release 清单，
//!    若官网已返回有效版本则严格以官网为准，确保后台灰度/回滚锁定版本策略不被绕过）。
//! 2. 使用 SemVer 精确比对当前安装器版本（`CARGO_PKG_VERSION`）与远端版本，严格只升不降，
//!    并自动跳过远端预发布版本（`-rc` / `-beta` 等），防止重放降级或误推不稳定包。
//! 3. 后台独立异步任务静默下载新版本瘦安装器（~4–10MB，支持 Range 断点续传、国内代理故障直连回退、
//!    多源回退、HTTPS 重定向白名单、DNS 解析后 IP 级防 SSRF、字节硬上限熔断与实时取消），
//!    落盘私有暂存目录并执行闭句柄 SHA-256 + 平台代码签名双重核验。
//! 4. 下载校验就绪后由用户点击「立即重启升级」触发原地替换：
//!    - Windows：若为全量离线包则先零拷贝 NTFS 硬链接锚定至本地组件缓存；写 `handoff.json` 与 `relaunch.flag`，
//!      以 `/S /D=<instdir>`（`/D=` 严格置尾无引号）拉起验签后的 NSIS 安装包静默覆盖，
//!      安装完毕由 `hooks.nsh` 借 `explorer.exe` 安全降权自动拉起新版，新版 `main()` 首行等待旧 PID 退出后再进入单实例锁。
//!    - macOS：前置检测只读卷 / App Translocation / 目录可写性 / ad-hoc 签名（防击穿 Keychain 掉登录）；
//!      可原地升级时静默挂载 `.dmg` 提取 `.app` 并二次校验 Bundle ID / 版本 / `codesign` 与 TeamIdentifier，
//!      通过同目录原子交换 + 10 秒 Health-Ack 握手文件实现新版崩溃自动回退旧版；不可原地替换时直接打开已验签本地 `.dmg`。

use crate::auth;
use crate::bundle::{self, BundleMode, OfflineBundle, host_target, sha256_file};
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_CHUNK_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_BODY_BYTES: usize = 256 * 1024;
/// 单个安装器包体绝对安全上限（兼顾瘦安装器 ~5MB 与极端情况下的全量离线包，防无限流 DoS）。
const MAX_INSTALLER_BYTES: u64 = 900 * 1024 * 1024;
/// 升级交接文件有效期（超过此时间视为过期残留，防止误等已复用的旧 PID）。
const HANDOFF_MAX_AGE_MS: u64 = 120_000;
const STAGING_MAX_AGE_SECS: u64 = 24 * 3600;
const APP_IDENTIFIER: &str = "com.tokenmatrix.setup";
const CLIENT_ID: &str = "matrix-setup";
const GITHUB_REPO: &str = "jasonmao-msj/matrix-setup";
const GITHUB_LATEST_MANIFEST_URL: &str =
    "https://github.com/jasonmao-msj/matrix-setup/releases/latest/download/release-manifest.json";
const GITHUB_RELEASES_LATEST_PAGE: &str =
    "https://github.com/jasonmao-msj/matrix-setup/releases/latest";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub published_at: Option<String>,
    pub file_size: Option<u64>,
    pub install_note: Option<String>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckResult {
    pub info: UpdateInfo,
    pub download_url: String,
    pub fallback_download_url: Option<String>,
    pub sha256: Option<String>,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Downloading,
    Verifying,
    ReadyToRestart,
    Applying,
    Failed,
}

impl UpdatePhase {
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Downloading | Self::Verifying | Self::Applying)
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadState {
    pub phase: UpdatePhase,
    pub target_version: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: Option<u8>,
    pub speed_bytes_per_sec: Option<u64>,
    pub source_label: Option<String>,
    pub can_apply_in_place: bool,
    pub in_place_block_reason: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReconcileStatus {
    PendingConfirm,
    Running,
    Completed,
    Deferred,
    NeedsAttention,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PostUpgradeNotice {
    pub from_version: String,
    pub to_version: String,
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub items: Vec<String>,
    pub reconcile_status: ReconcileStatus,
    pub deferred_reason: Option<String>,
    #[serde(default)]
    pub pending_components: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct InPlaceCapability {
    pub can_apply: bool,
    pub reason: Option<String>,
}

/// 后端私有持有的已验签暂存更新包元数据（前端不可见、不可伪造路径）。
#[derive(Debug, Clone)]
pub struct StagedUpdateArtifact {
    pub version: String,
    pub target: String,
    pub installer_path: PathBuf,
    pub sha256: String,
    pub staged_app_path: Option<PathBuf>,
    pub can_apply_in_place: bool,
    pub in_place_block_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyUpdateOutcome {
    /// 已交接给静默更新器/原子替换守护进程，当前进程应立即退出以释放文件与单实例锁。
    ExitNow,
    /// 当前环境不适合原地静默替换（如 macOS 只读 DMG / ad-hoc 签名），已直接打开验签后的本地安装包。
    OpenedInstaller { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateHandoff {
    pub old_pid: u32,
    pub from_version: String,
    pub target_version: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct UpdateDownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: u64,
    pub source_label: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebsiteDownloadsResponse {
    #[serde(default)]
    clients: Vec<WebsiteClientEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebsiteClientEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    files: Vec<WebsiteFileEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebsiteFileEntry {
    #[serde(default)]
    os: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GithubReleaseManifest {
    #[serde(default)]
    version: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    packages: BTreeMap<String, GithubPackageEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GithubPackageEntry {
    #[serde(default)]
    download_url: String,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn normalize_optional_sha256(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_sha256_hex(s))
}

pub fn parse_semver(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    let clean = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if clean.is_empty() {
        return None;
    }
    Version::parse(clean).ok()
}

/// 纯函数：判断远端版本是否严格高于当前版本（严格只升不降，防降级重放攻击）。
/// 当前版本为正式版时，自动跳过远端预发布版本（`-rc` / `-beta` 等），避免误推不稳定包。
pub fn is_newer_version(current_raw: &str, latest_raw: &str) -> bool {
    let (Some(current), Some(latest)) = (parse_semver(current_raw), parse_semver(latest_raw)) else {
        return false;
    };
    if !latest.pre.is_empty() && current.pre.is_empty() {
        return false;
    }
    latest > current
}

pub fn parse_target_os_arch(target: &str) -> Option<(&str, &str)> {
    let (os, arch) = target.trim().split_once('-')?;
    let valid_os = matches!(os, "windows" | "macos" | "linux");
    let valid_arch = matches!(arch, "x64" | "arm64");
    if valid_os && valid_arch {
        Some((os, arch))
    } else {
        None
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

fn has_proxy_env() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .iter()
    .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()))
}

fn is_domestic_or_loopback_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "token-matrix.com"
        || lower.ends_with(".token-matrix.com")
        || lower.ends_with(".myqcloud.com")
        || lower.ends_with(".aliyuncs.com")
        || is_loopback_host(&lower)
}

fn has_path_traversal(path: &str) -> bool {
    path.split('/').any(|seg| seg == "..")
}

/// 校验更新下载 URL 仅指向当前官网下载接口/首页或本仓库 GitHub Releases。
pub fn is_trusted_download_url(url: &str, site_root: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return false;
    }
    let path = parsed.path();
    if has_path_traversal(path) {
        return false;
    }

    if let Ok(site) = reqwest::Url::parse(site_root.trim()) {
        if parsed.host_str() == site.host_str()
            && parsed.port_or_known_default() == site.port_or_known_default()
        {
            return parsed.scheme() == site.scheme()
                && (path.is_empty()
                    || path == "/"
                    || path.starts_with("/api/downloads/file/")
                    || path.starts_with("/downloads/"));
        }
    }

    if parsed.scheme() == "https" {
        if let Some(host) = parsed.host_str() {
            let lower = host.to_ascii_lowercase();
            if lower == "github.com" {
                let prefix = format!("/{GITHUB_REPO}/releases/");
                if path.starts_with(&prefix) {
                    return true;
                }
            } else if is_trusted_cdn_or_object_storage_host(&lower) {
                return true;
            }
        }
    }

    false
}

fn is_trusted_cdn_or_object_storage_host(lower: &str) -> bool {
    lower == "token-matrix.com"
        || lower.ends_with(".token-matrix.com")
        || lower.ends_with(".myqcloud.com")
        || lower.ends_with(".aliyuncs.com")
        || lower.ends_with(".r2.cloudflarestorage.com")
        || lower.ends_with(".amazonaws.com")
        || lower.ends_with(".cloudfront.net")
}

/// 校验后台二进制下载重定向目标（如官网 `/api/downloads/file/...` 302 至腾讯云 COS / 阿里云 OSS / S3 / R2 / GitHub Assets）。
pub fn is_trusted_binary_redirect_url(
    url: &reqwest::Url,
    site_root: &str,
    allow_loopback: bool,
) -> bool {
    if url.username() != "" || url.password().is_some() {
        return false;
    }
    if has_path_traversal(url.path()) {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if allow_loopback && is_loopback_host(&lower) {
        return matches!(url.scheme(), "http" | "https");
    }
    if url.scheme() != "https" {
        return false;
    }
    if let Ok(site) = reqwest::Url::parse(site_root.trim()) {
        if site
            .host_str()
            .is_some_and(|sh| sh.eq_ignore_ascii_case(&lower))
        {
            return true;
        }
    }
    is_trusted_cdn_or_object_storage_host(&lower) || is_trusted_github_redirect_host(&lower)
}

/// IP 级 SSRF 防护：拦截环回、私网、链路本地（含云元数据 `169.254.169.254`）、CGNAT 与保留网段。
pub fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_reserved_v4(v4),
        IpAddr::V6(v6) => is_private_or_reserved_v6(v6),
    }
}

fn is_private_or_reserved_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_documentation()
        // 100.64.0.0/10 CGNAT & 0.0.0.0/8 & 240.0.0.0/4 reserved
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        || o[0] == 0
        || o[0] >= 240
}

fn is_private_or_reserved_v6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_private_or_reserved_v4(mapped);
    }
    let seg0 = v6.segments()[0];
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // fc00::/7 Unique Local
        || (seg0 & 0xfe00) == 0xfc00
        // fe80::/10 Link-Local
        || (seg0 & 0xffc0) == 0xfe80
}

pub async fn validate_host_ips_not_private(url_str: &str, allow_loopback: bool) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url_str).map_err(|e| format!("更新地址格式无效: {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "更新地址缺少主机名".to_string())?
        .to_owned();
    if allow_loopback && is_loopback_host(&host) {
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs = tokio::task::spawn_blocking(move || (host.as_str(), port).to_socket_addrs())
        .await
        .map_err(|e| format!("DNS 校验任务异常: {e}"))?
        .map_err(|e| format!("解析更新服务器地址失败: {e}"))?;
    let mut resolved_any = false;
    for sock in addrs {
        resolved_any = true;
        if is_private_or_reserved_ip(sock.ip()) {
            return Err(format!(
                "安全拦截：更新目标解析到受限内网地址 ({})",
                sock.ip()
            ));
        }
    }
    if !resolved_any {
        return Err("更新服务器域名未返回任何有效地址".into());
    }
    Ok(())
}

pub fn default_download_url_with_root(site_root: &str, target: &str) -> String {
    let base = site_root.trim().trim_end_matches('/');
    let resolved_target = if parse_target_os_arch(target).is_some() {
        target.to_owned()
    } else {
        host_target()
    };
    if let Some((os, arch)) = parse_target_os_arch(&resolved_target) {
        format!("{base}/api/downloads/file/{CLIENT_ID}/{os}/{arch}")
    } else {
        base.to_owned()
    }
}

pub fn default_github_asset_url(version: &str, target: &str) -> Option<String> {
    let clean_ver = parse_semver(version)?.to_string();
    let (os, _arch) = parse_target_os_arch(target)?;
    let ext = match os {
        "windows" => "exe",
        "macos" => "dmg",
        "linux" => "deb",
        _ => return None,
    };
    Some(format!(
        "https://github.com/{GITHUB_REPO}/releases/download/v{clean_ver}/token-matrix-setup-{clean_ver}-{target}.{ext}"
    ))
}

pub fn pinned_github_manifest_url(version: &str) -> Option<String> {
    let clean_ver = parse_semver(version)?.to_string();
    Some(format!(
        "https://github.com/{GITHUB_REPO}/releases/download/v{clean_ver}/release-manifest.json"
    ))
}

pub fn parse_website_downloads_response(
    body: &[u8],
    current_version: &str,
    target: &str,
    site_root: &str,
) -> Result<UpdateCheckResult, String> {
    let doc: WebsiteDownloadsResponse =
        serde_json::from_slice(body).map_err(|e| format!("解析官网版本清单 JSON 失败: {e}"))?;
    let client = doc
        .clients
        .into_iter()
        .find(|c| c.id == CLIENT_ID)
        .ok_or_else(|| "官网版本清单未包含 matrix-setup 条目".to_string())?;

    let latest_parsed = parse_semver(&client.version)
        .ok_or_else(|| format!("官网版本号格式无效: {}", client.version))?;
    let latest_version = latest_parsed.to_string();
    let current_clean = parse_semver(current_version)
        .map(|v| v.to_string())
        .unwrap_or_else(|| current_version.trim().to_owned());

    let effective_target = if parse_target_os_arch(target).is_some() {
        target.to_owned()
    } else {
        host_target()
    };
    let target_pair = parse_target_os_arch(&effective_target);

    let matched_file = target_pair.and_then(|(os, arch)| {
        client
            .files
            .into_iter()
            .find(|f| f.os.eq_ignore_ascii_case(os) && f.arch.eq_ignore_ascii_case(arch))
    });

    let base = site_root.trim().trim_end_matches('/');
    let mut download_url = default_download_url_with_root(base, &effective_target);
    let mut file_size = None;
    let mut install_note = None;
    let mut sha256 = None;
    let mut file_name = None;

    if let Some(file) = matched_file {
        file_size = file.size;
        sha256 = normalize_optional_sha256(file.sha256);
        file_name = file
            .file_name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\'));
        install_note = file
            .note
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());

        let raw_url = file.url.trim();
        let candidate = if raw_url.starts_with('/') {
            format!("{base}{raw_url}")
        } else {
            raw_url.to_owned()
        };
        if is_trusted_download_url(&candidate, base) {
            download_url = candidate;
        }
    }

    let has_update = is_newer_version(&current_clean, &latest_version);
    let fallback_download_url = if is_loopback_url(base) {
        None
    } else {
        default_github_asset_url(&latest_version, &effective_target)
    };

    Ok(UpdateCheckResult {
        info: UpdateInfo {
            current_version: current_clean,
            latest_version,
            has_update,
            published_at: client
                .published_at
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            file_size,
            install_note,
            source: "website".into(),
            sha256: sha256.clone(),
        },
        download_url,
        fallback_download_url,
        sha256,
        file_name,
    })
}

pub fn parse_github_release_manifest(
    body: &[u8],
    current_version: &str,
    target: &str,
    site_root: &str,
) -> Result<UpdateCheckResult, String> {
    let doc: GithubReleaseManifest = serde_json::from_slice(body)
        .map_err(|e| format!("解析 GitHub 发布清单 JSON 失败: {e}"))?;
    if doc.prerelease {
        return Err("跳过 GitHub 预发布版本".into());
    }

    let latest_parsed = parse_semver(&doc.version)
        .ok_or_else(|| format!("GitHub 清单版本号格式无效: {}", doc.version))?;
    let latest_version = latest_parsed.to_string();
    let current_clean = parse_semver(current_version)
        .map(|v| v.to_string())
        .unwrap_or_else(|| current_version.trim().to_owned());

    let effective_target = if parse_target_os_arch(target).is_some() {
        target.to_owned()
    } else {
        host_target()
    };

    let mut download_url = GITHUB_RELEASES_LATEST_PAGE.to_owned();
    let mut file_size = None;
    let mut sha256 = None;
    let mut file_name = None;
    if let Some(pkg) = doc.packages.get(&effective_target) {
        file_size = pkg.size;
        sha256 = normalize_optional_sha256(pkg.sha256.clone());
        file_name = pkg
            .file_name
            .clone()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\'));
        let candidate = pkg.download_url.trim();
        if is_trusted_download_url(candidate, site_root) {
            download_url = candidate.to_owned();
        }
    }

    let has_update = is_newer_version(&current_clean, &latest_version);

    Ok(UpdateCheckResult {
        info: UpdateInfo {
            current_version: current_clean,
            latest_version,
            has_update,
            published_at: doc
                .published_at
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            file_size,
            install_note: None,
            source: "github".into(),
            sha256: sha256.clone(),
        },
        download_url,
        fallback_download_url: None,
        sha256,
        file_name,
    })
}

fn build_website_client(force_direct: bool) -> Result<Client, String> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("TokenMatrixSetup/", env!("CARGO_PKG_VERSION")));
    if force_direct {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化版本检查客户端失败: {e}"))
}

fn is_trusted_github_redirect_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}

fn build_github_client(allow_loopback: bool) -> Result<Client, String> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.stop();
        }
        let url = attempt.url();
        let host = url.host_str().unwrap_or("");
        let allowed = if allow_loopback && is_loopback_host(host) {
            matches!(url.scheme(), "http" | "https")
        } else {
            url.scheme() == "https" && is_trusted_github_redirect_host(host)
        };
        if allowed {
            attempt.follow()
        } else {
            attempt.error("拒绝跳转到非可信 GitHub 下载域名")
        }
    });

    let mut builder = Client::builder()
        .redirect(policy)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("TokenMatrixSetup/", env!("CARGO_PKG_VERSION")));
    if allow_loopback {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化 GitHub 版本检查客户端失败: {e}"))
}

fn build_binary_download_client(
    site_root: String,
    allow_loopback: bool,
    force_direct: bool,
) -> Result<Client, String> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.stop();
        }
        let target = attempt.url();
        if is_trusted_binary_redirect_url(target, &site_root, allow_loopback) {
            attempt.follow()
        } else {
            attempt.error("拒绝跳转到非可信安装包下载域名")
        }
    });

    let mut builder = Client::builder()
        .redirect(policy)
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .user_agent(concat!("TokenMatrixSetup/", env!("CARGO_PKG_VERSION")));
    if force_direct || allow_loopback {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化安装包下载客户端失败: {e}"))
}

async fn read_bounded_body(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("读取版本清单响应流失败: {e}"))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err("版本清单响应体积超出安全上限".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn fetch_website_downloads(
    url: &str,
    current_version: &str,
    target: &str,
    site_root: &str,
) -> Result<UpdateCheckResult, String> {
    let loopback = is_loopback_url(url);
    let domestic = is_domestic_or_loopback_url(url);

    let mut modes: Vec<bool> = Vec::with_capacity(2);
    if loopback {
        modes.push(true);
    } else if domestic && has_proxy_env() {
        modes.push(true);
        modes.push(false);
    } else {
        modes.push(false);
        if domestic {
            modes.push(true);
        }
    }

    let mut last_err = String::new();
    for force_direct in modes {
        let client = build_website_client(force_direct)?;
        match client.get(url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    last_err = format!("官网版本接口返回 HTTP {}", status.as_u16());
                    continue;
                }
                let body = read_bounded_body(resp).await?;
                return parse_website_downloads_response(&body, current_version, target, site_root);
            }
            Err(e) => {
                last_err = format!("连接官网版本接口失败: {e}");
            }
        }
    }
    Err(last_err)
}

async fn fetch_github_manifest(
    url: &str,
    current_version: &str,
    target: &str,
    site_root: &str,
) -> Result<UpdateCheckResult, String> {
    let allow_loopback = is_loopback_url(url);
    let client = build_github_client(allow_loopback)?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("连接 GitHub 版本清单失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("GitHub 版本清单返回 HTTP {}", status.as_u16()));
    }
    let body = read_bounded_body(resp).await?;
    parse_github_release_manifest(&body, current_version, target, site_root)
}

/// 查询最新安装器版本：优先查官网 `/api/downloads`（国内高速直达且尊重后台版本锁定），
/// 仅在官网不可达时回退查询 GitHub Release 清单。
pub async fn check_latest_version(
    current_version: &str,
    target: &str,
) -> Result<UpdateCheckResult, String> {
    let site_root = auth::effective_website_root();
    let fallback = if is_loopback_url(&site_root) {
        None
    } else {
        Some(GITHUB_LATEST_MANIFEST_URL)
    };
    check_latest_version_with_bases(current_version, target, &site_root, fallback).await
}

pub async fn check_latest_version_with_bases(
    current_version: &str,
    target: &str,
    site_root: &str,
    github_manifest_url: Option<&str>,
) -> Result<UpdateCheckResult, String> {
    let base = site_root.trim().trim_end_matches('/');
    let website_url = format!("{base}/api/downloads");

    match fetch_website_downloads(&website_url, current_version, target, base).await {
        Ok(result) => Ok(result),
        Err(primary_err) => {
            if let Some(gh_url) = github_manifest_url {
                fetch_github_manifest(gh_url, current_version, target, base)
                    .await
                    .map_err(|gh_err| format!("{primary_err}; 回退检查失败: {gh_err}"))
            } else {
                Err(primary_err)
            }
        }
    }
}

/// 使用系统默认浏览器打开已校验可信的新版安装包下载地址（降级兜底）。
pub fn open_update_download(cached_url: Option<&str>, target: &str) -> Result<(), String> {
    let site_root = auth::effective_website_root();
    let url = match cached_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) if is_trusted_download_url(u, &site_root) => u.to_owned(),
        _ => default_download_url_with_root(&site_root, target),
    };
    if !is_trusted_download_url(&url, &site_root) {
        return Err("新版安装包下载地址校验未通过".into());
    }
    auth::open_external_url(&url)
}

// ---------------------------------------------------------------------------
// 在线静默下载、校验与三端原地安全升级引擎
// ---------------------------------------------------------------------------

/// 跨进程确定性的更新私有目录（Windows 上与 NSIS `$LOCALAPPDATA\com.tokenmatrix.setup\updates` 严格一致）。
pub fn updates_root_dir() -> Result<PathBuf, String> {
    if let Ok(custom) = std::env::var("TOKEN_MATRIX_UPDATES_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let base = dirs::data_local_dir()
        .or_else(dirs::cache_dir)
        .ok_or_else(|| "无法定位本地应用数据目录".to_string())?;
    Ok(base.join(APP_IDENTIFIER).join("updates"))
}

pub fn handoff_file_path(updates_root: &Path) -> PathBuf {
    updates_root.join("handoff.json")
}

pub fn relaunch_flag_path(updates_root: &Path) -> PathBuf {
    updates_root.join("relaunch.flag")
}

pub fn swap_health_file_path(updates_root: &Path) -> PathBuf {
    updates_root.join("swap-health.json")
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(format!("安全拦截：拒绝使用符号链接目录 {}", dir.display()));
        }
    }
    fs::create_dir_all(dir)
        .map_err(|e| format!("创建私有更新目录 {} 失败: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// 清理超过 24 小时的历史孤儿暂存目录，避免异常中断留下垃圾安装包。
pub fn cleanup_stale_staging(updates_root: &Path) {
    let staging_root = updates_root.join("staging");
    let Ok(entries) = fs::read_dir(&staging_root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age.as_secs() >= STAGING_MAX_AGE_SECS);
        if is_old {
            if meta.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

pub fn write_handoff(updates_root: &Path, handoff: &UpdateHandoff) -> Result<(), String> {
    ensure_private_dir(updates_root)?;
    let path = handoff_file_path(updates_root);
    let bytes = serde_json::to_vec_pretty(handoff)
        .map_err(|e| format!("序列化更新交接信息失败: {e}"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(updates_root)
        .map_err(|e| format!("创建交接临时文件失败: {e}"))?;
    tmp.write_all(&bytes)
        .map_err(|e| format!("写入交接临时文件失败: {e}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("同步交接文件失败: {e}"))?;
    tmp.persist(&path)
        .map_err(|e| format!("原子落盘 handoff.json 失败: {}", e.error))?;
    Ok(())
}

pub fn read_handoff(updates_root: &Path) -> Option<UpdateHandoff> {
    let raw = fs::read_to_string(handoff_file_path(updates_root)).ok()?;
    serde_json::from_str::<UpdateHandoff>(&raw).ok()
}

/// 在 `main()` 最首行（早于 `tauri_plugin_single_instance` 初始化）调用：
/// 若检测到极近期的升级交接记录，阻塞等待旧版 PID 退出后再进入单实例锁，避免新旧实例撞锁双退。
pub fn wait_for_previous_instance_if_handoff() {
    let Ok(root) = updates_root_dir() else {
        return;
    };
    let Some(handoff) = read_handoff(&root) else {
        return;
    };
    let age_ms = now_ms().saturating_sub(handoff.created_at_ms);
    if age_ms > HANDOFF_MAX_AGE_MS {
        let _ = fs::remove_file(handoff_file_path(&root));
        return;
    }
    let current_pid = std::process::id();
    if handoff.old_pid == 0 || handoff.old_pid == current_pid {
        return;
    }
    wait_for_pid_exit(handoff.old_pid, Duration::from_secs(12));
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, max_wait: Duration) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
    };

    unsafe {
        let handle = OpenProcess(SYNCHRONIZATION_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            let ms = max_wait.as_millis().min(u32::MAX as u128) as u32;
            let _ = WaitForSingleObject(handle, ms);
            let _ = CloseHandle(handle);
        }
    }
    // 给 WebView2 子进程树留出极短句柄释放缓冲
    std::thread::sleep(Duration::from_millis(250));
}

#[cfg(not(windows))]
fn wait_for_pid_exit(pid: u32, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        let still_alive = std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !still_alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// 新版应用 `setup()` 完成就绪后调用：
/// 1. 立即删除 macOS `swap-health.json` 向替换守护进程签收“新版已健康启动”，停止回滚倒计时；
/// 2. 清理过期的 `relaunch.flag` 与超过 24 小时的孤儿暂存安装包；
/// 3. 若存在有效 `handoff.json` 且目标版本与当前运行版本一致，消费并返回交接记录以触发重启后自动收敛。
pub fn acknowledge_post_upgrade_startup(current_version: &str) -> Option<UpdateHandoff> {
    let root = updates_root_dir().ok()?;
    acknowledge_post_upgrade_startup_in(&root, current_version)
}

pub fn acknowledge_post_upgrade_startup_in(
    updates_root: &Path,
    current_version: &str,
) -> Option<UpdateHandoff> {
    let _ = fs::remove_file(swap_health_file_path(updates_root));
    let _ = fs::remove_file(relaunch_flag_path(updates_root));
    cleanup_stale_staging(updates_root);

    let handoff = read_handoff(updates_root)?;
    let _ = fs::remove_file(handoff_file_path(updates_root));
    let age_ms = now_ms().saturating_sub(handoff.created_at_ms);
    if age_ms > HANDOFF_MAX_AGE_MS * 5 {
        return None;
    }
    let cur = parse_semver(current_version);
    let from = parse_semver(&handoff.from_version);
    if let (Some(c), Some(f)) = (cur, from) {
        if c > f {
            return Some(handoff);
        }
    }
    None
}

/// 探测当前运行环境是否具备“零向导原地静默升级”能力。
pub fn inspect_in_place_capability() -> InPlaceCapability {
    #[cfg(windows)]
    {
        match std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
            Some(dir) if dir.is_dir() => InPlaceCapability {
                can_apply: true,
                reason: None,
            },
            _ => InPlaceCapability {
                can_apply: false,
                reason: Some("无法定位当前安装目录，将打开已校验的新版安装包".into()),
            },
        }
    }

    #[cfg(target_os = "macos")]
    {
        inspect_macos_in_place_capability()
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        InPlaceCapability {
            can_apply: false,
            reason: Some("当前系统暂不支持免密码原地替换，将为您打开已校验的新版安装包".into()),
        }
    }
}

#[cfg(target_os = "macos")]
fn locate_current_macos_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Token Matrix.app/Contents/MacOS/<bin>
    let macos_dir = exe.parent()?;
    let contents_dir = macos_dir.parent()?;
    let app_dir = contents_dir.parent()?;
    if app_dir.extension().and_then(|e| e.to_str()) == Some("app") && app_dir.is_dir() {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn inspect_macos_codesign_team_id(app_path: &Path) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(app_path)
        .output()
        .ok()?;
    // codesign -dv 输出在 stderr
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for line in combined.lines() {
        if let Some(rest) = line.strip_prefix("TeamIdentifier=") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() && trimmed != "not set" {
                return Some(trimmed.to_owned());
            }
            return None;
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn inspect_macos_in_place_capability() -> InPlaceCapability {
    let Some(app_path) = locate_current_macos_app_bundle() else {
        return InPlaceCapability {
            can_apply: false,
            reason: Some("当前运行在开发目录而非 .app 包中，将打开已下载的新版安装包".into()),
        };
    };
    let path_str = app_path.to_string_lossy();
    if path_str.starts_with("/Volumes/") {
        return InPlaceCapability {
            can_apply: false,
            reason: Some("当前直接从只读磁盘镜像运行，请将应用拖入「应用程序」文件夹后再升级".into()),
        };
    }
    if path_str.contains("/AppTranslocation/") {
        return InPlaceCapability {
            can_apply: false,
            reason: Some("当前处于 macOS 安全隔离目录，请先将应用移至「应用程序」文件夹后再升级".into()),
        };
    }
    let Some(parent) = app_path.parent() else {
        return InPlaceCapability {
            can_apply: false,
            reason: Some("无法定位应用所在目录，将打开已下载的新版安装包".into()),
        };
    };
    // 探测应用父目录是否对当前用户可写
    let probe_ok = tempfile::NamedTempFile::new_in(parent).is_ok();
    if !probe_ok {
        return InPlaceCapability {
            can_apply: false,
            reason: Some("当前账号对「应用程序」目录无写权限，下载完成后将直接打开安装包供您替换".into()),
        };
    }

    let allow_adhoc = std::env::var("MATRIX_SETUP_ALLOW_ADHOC_UPDATE").as_deref() == Ok("1");
    if !allow_adhoc && inspect_macos_codesign_team_id(&app_path).is_none() {
        return InPlaceCapability {
            can_apply: false,
            reason: Some("当前安装包为本地未签名版本，为保护系统钥匙串登录态，下载完成后将打开安装包手动替换".into()),
        };
    }

    InPlaceCapability {
        can_apply: true,
        reason: None,
    }
}

fn default_installer_filename(version: &str, target: &str, custom_name: Option<&str>) -> String {
    if let Some(name) = custom_name {
        let trimmed = name.trim();
        if !trimmed.is_empty()
            && !trimmed.contains('/')
            && !trimmed.contains('\\')
            && !trimmed.contains("..")
        {
            return trimmed.to_owned();
        }
    }
    let ext = match parse_target_os_arch(target).map(|(os, _)| os) {
        Some("windows") => "exe",
        Some("macos") => "dmg",
        Some("linux") => "deb",
        _ => "bin",
    };
    let clean_ver = parse_semver(version)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "latest".into());
    format!("token-matrix-setup-{clean_ver}-{target}.{ext}")
}

fn source_label_for_update_url(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            let lower = host.to_ascii_lowercase();
            if lower.contains("token-matrix.com") || lower.ends_with(".myqcloud.com") {
                return "国内加速通道".into();
            }
            if lower.contains("github.com") || lower.contains("githubusercontent.com") {
                return "GitHub 备用源".into();
            }
            if is_loopback_host(&lower) {
                return "本地测试源".into();
            }
            return lower;
        }
    }
    "官方通道".into()
}

/// 当官网 `/api/downloads` 暂未直接下发 `sha256` 时，尝试按**官网已批准的精确版本号 `v{latest_version}`**
/// 读取同版本 GitHub `release-manifest.json` 补齐权威 SHA-256 与备用下载链接（绝不查 `releases/latest`）。
async fn enrich_checksum_from_pinned_manifest(
    check: &UpdateCheckResult,
    target: &str,
    site_root: &str,
) -> (Option<String>, Option<u64>, Option<String>) {
    let mut expected_sha = check.sha256.clone();
    let mut expected_size = check.info.file_size;
    let mut fallback_url = check.fallback_download_url.clone();

    if expected_sha.is_some() || is_loopback_url(site_root) {
        return (expected_sha, expected_size, fallback_url);
    }
    let Some(pinned_url) = pinned_github_manifest_url(&check.info.latest_version) else {
        return (expected_sha, expected_size, fallback_url);
    };
    if let Ok(gh) =
        fetch_github_manifest(&pinned_url, &check.info.current_version, target, site_root).await
    {
        if gh.info.latest_version == check.info.latest_version {
            if expected_sha.is_none() {
                expected_sha = gh.sha256;
            }
            if expected_size.is_none() {
                expected_size = gh.info.file_size;
            }
            if fallback_url.is_none() && is_trusted_download_url(&gh.download_url, site_root) {
                fallback_url = Some(gh.download_url);
            }
        }
    }
    (expected_sha, expected_size, fallback_url)
}

async fn download_from_single_url(
    client: &Client,
    url: &str,
    dest_part: &Path,
    expected_size: Option<u64>,
    source_label: &str,
    cancel_rx: &watch::Receiver<bool>,
    on_progress: &Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
) -> Result<u64, String> {
    if *cancel_rx.borrow() {
        return Err("已取消在线升级下载".into());
    }
    let existing_len = fs::metadata(dest_part).map(|m| m.len()).unwrap_or(0);
    let can_resume = existing_len > 0
        && expected_size.map_or(existing_len < MAX_INSTALLER_BYTES, |exp| existing_len < exp);

    let mut req = client.get(url);
    if can_resume {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing_len}-"));
    }

    let mut resp = tokio::time::timeout(DOWNLOAD_CONNECT_TIMEOUT, req.send())
        .await
        .map_err(|_| "连接安装包下载源超时".to_string())?
        .map_err(|e| format!("请求安装包失败: {e}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        let _ = fs::remove_file(dest_part);
        return Err("断点续传位置失效，将重新下载".into());
    }
    if !status.is_success() {
        return Err(format!("安装包下载返回 HTTP {}", status.as_u16()));
    }

    let is_partial = status == reqwest::StatusCode::PARTIAL_CONTENT && can_resume;
    let resume_offset = if is_partial { existing_len } else { 0 };

    let content_len = resp.content_length();
    let resolved_total = match (is_partial, content_len, expected_size) {
        (true, Some(rem), _) => Some(resume_offset.saturating_add(rem)),
        (false, Some(len), _) => Some(len),
        (_, None, exp) => exp,
    };

    // 首包 Content-Length 预检：不匹配期望体积或超过安全硬上限时在读取首字节前即刻熔断
    if let (Some(exp), Some(tot)) = (expected_size, resolved_total) {
        if exp > 0 && tot != exp {
            return Err(format!(
                "安装包体积与版本清单不一致（期望 {exp} 字节，实际 {tot} 字节）"
            ));
        }
    }
    if let Some(tot) = resolved_total {
        if tot > MAX_INSTALLER_BYTES {
            return Err(format!("安装包体积超出安全上限 ({tot} 字节)"));
        }
    }

    let mut file = if is_partial {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(dest_part)
            .map_err(|e| format!("打开断点续传文件失败: {e}"))?
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dest_part)
            .map_err(|e| format!("创建临时安装包文件失败: {e}"))?
    };

    let mut downloaded = resume_offset;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    on_progress(UpdateDownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: resolved_total,
        speed_bytes_per_sec: 0,
        source_label: source_label.to_owned(),
    });

    loop {
        if *cancel_rx.borrow() {
            return Err("已取消在线升级下载".into());
        }
        let next_chunk = tokio::time::timeout(DOWNLOAD_CHUNK_TIMEOUT, resp.chunk())
            .await
            .map_err(|_| "下载安装包数据流超时".to_string())?
            .map_err(|e| format!("读取安装包数据流失败: {e}"))?;
        let Some(chunk) = next_chunk else {
            break;
        };
        let next_total = downloaded.saturating_add(chunk.len() as u64);
        if next_total > MAX_INSTALLER_BYTES {
            return Err("安装包下载体积超出安全上限，已中止".into());
        }
        if let Some(exp) = expected_size {
            if exp > 0 && next_total > exp {
                return Err(format!(
                    "安装包下载体积超出清单声明（期望 {exp} 字节）"
                ));
            }
        }
        file.write_all(&chunk)
            .map_err(|e| format!("写入临时安装包失败: {e}"))?;
        downloaded = next_total;

        if last_emit.elapsed() >= Duration::from_millis(120) {
            let elapsed_secs = started.elapsed().as_secs_f64().max(0.05);
            let session_bytes = downloaded.saturating_sub(resume_offset) as f64;
            on_progress(UpdateDownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: resolved_total,
                speed_bytes_per_sec: (session_bytes / elapsed_secs) as u64,
                source_label: source_label.to_owned(),
            });
            last_emit = Instant::now();
        }
    }

    file.sync_all()
        .map_err(|e| format!("同步安装包磁盘缓存失败: {e}"))?;
    drop(file);

    if downloaded == 0 {
        return Err("下载到的安装包为空文件".into());
    }
    if let Some(exp) = expected_size {
        if exp > 0 && downloaded != exp {
            return Err(format!(
                "安装包下载不完整（期望 {exp} 字节，实际 {downloaded} 字节）"
            ));
        }
    }

    let elapsed_secs = started.elapsed().as_secs_f64().max(0.05);
    let session_bytes = downloaded.saturating_sub(resume_offset) as f64;
    on_progress(UpdateDownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: resolved_total.or(Some(downloaded)),
        speed_bytes_per_sec: (session_bytes / elapsed_secs) as u64,
        source_label: source_label.to_owned(),
    });

    Ok(downloaded)
}

#[cfg(windows)]
fn query_windows_authenticode_status(path: &Path) -> Option<(String, String)> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let out = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$s = Get-AuthenticodeSignature -LiteralPath $env:TM_VERIFY_PATH; \
             $tp = if ($s.SignerCertificate) { $s.SignerCertificate.Thumbprint } else { '' }; \
             Write-Output ($s.Status.ToString() + '|' + $tp)",
        ])
        .env("TM_VERIFY_PATH", path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .to_owned();
    let (status, thumbprint) = line.split_once('|')?;
    Some((status.trim().to_owned(), thumbprint.trim().to_owned()))
}

#[cfg(windows)]
fn verify_windows_installer_signature(staged_installer: &Path) -> Result<(), String> {
    let cur_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    let Some((cur_status, _cur_tp)) = query_windows_authenticode_status(&cur_exe) else {
        return Ok(());
    };
    if !cur_status.eq_ignore_ascii_case("Valid") {
        // 当前运行的是开发/未签名版本，不阻断测试
        return Ok(());
    }
    let Some((new_status, _new_tp)) = query_windows_authenticode_status(staged_installer) else {
        return Err("无法核验新版安装包数字签名，已中止自动升级".into());
    };
    if !new_status.eq_ignore_ascii_case("Valid") {
        return Err(format!(
            "安全拦截：新版安装包数字签名校验未通过（状态={new_status}），拒绝覆盖已签名的当前版本"
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn extract_and_verify_macos_app(
    dmg_path: &Path,
    target_version: &str,
    cur_app: &Path,
) -> Result<PathBuf, String> {
    let app_parent = cur_app
        .parent()
        .ok_or_else(|| "无法定位当前 .app 所在目录".to_string())?;
    let mount_dir = tempfile::Builder::new()
        .prefix("tm-upd-mnt-")
        .tempdir()
        .map_err(|e| format!("创建镜像挂载目录失败: {e}"))?;

    let attach = tokio::process::Command::new("/usr/bin/hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(mount_dir.path())
        .arg(dmg_path)
        .output()
        .await
        .map_err(|e| format!("挂载新版 DMG 失败: {e}"))?;
    if !attach.status.success() {
        return Err(format!(
            "挂载新版 DMG 失败: {}",
            String::from_utf8_lossy(&attach.stderr).trim()
        ));
    }

    let staged_app = app_parent.join(format!(
        ".Token Matrix.update-{}-{}.app",
        std::process::id(),
        now_ms()
    ));

    let extract_res: Result<PathBuf, String> = async {
        let mut src_app = None;
        for entry in fs::read_dir(mount_dir.path())
            .map_err(|e| format!("读取 DMG 卷内容失败: {e}"))?
            .flatten()
        {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("app") && p.is_dir() {
                src_app = Some(p);
                break;
            }
        }
        let src_app = src_app.ok_or_else(|| "新版 DMG 镜像中未找到 .app 应用包".to_string())?;

        if staged_app.exists() {
            let _ = fs::remove_dir_all(&staged_app);
        }
        let ditto = tokio::process::Command::new("/usr/bin/ditto")
            .arg(&src_app)
            .arg(&staged_app)
            .output()
            .await
            .map_err(|e| format!("解包新版 .app 失败: {e}"))?;
        if !ditto.status.success() {
            return Err(format!(
                "解包新版 .app 失败: {}",
                String::from_utf8_lossy(&ditto.stderr).trim()
            ));
        }

        // 核验 CFBundleIdentifier 与版本号
        let plist = staged_app.join("Contents/Info.plist");
        let bid_out = tokio::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :CFBundleIdentifier"])
            .arg(&plist)
            .output()
            .await
            .map_err(|e| format!("读取新版 Info.plist 失败: {e}"))?;
        let bundle_id = String::from_utf8_lossy(&bid_out.stdout).trim().to_owned();
        if bundle_id != APP_IDENTIFIER {
            return Err(format!(
                "安全拦截：新版应用标识不匹配（期望 {APP_IDENTIFIER}，实际 {bundle_id}）"
            ));
        }

        let ver_out = tokio::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :CFBundleShortVersionString"])
            .arg(&plist)
            .output()
            .await
            .map_err(|e| format!("读取新版版本号失败: {e}"))?;
        let actual_ver = String::from_utf8_lossy(&ver_out.stdout).trim().to_owned();
        if parse_semver(&actual_ver) != parse_semver(target_version) {
            return Err(format!(
                "安全拦截：解包出的应用版本 ({actual_ver}) 与目标版本 ({target_version}) 不一致"
            ));
        }

        // 核验代码签名完整性与 TeamIdentifier 一致性
        let verify_sig = tokio::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&staged_app)
            .output()
            .await
            .map_err(|e| format!("校验新版 .app 代码签名失败: {e}"))?;
        if !verify_sig.status.success() {
            return Err(format!(
                "安全拦截：新版 .app 代码签名校验未通过: {}",
                String::from_utf8_lossy(&verify_sig.stderr).trim()
            ));
        }

        if let Some(cur_team) = inspect_macos_codesign_team_id(cur_app) {
            let new_team = inspect_macos_codesign_team_id(&staged_app);
            if new_team.as_deref() != Some(cur_team.as_str()) {
                return Err(format!(
                    "安全拦截：新版 .app 签名团队标识 ({new_team:?}) 与当前版本 ({cur_team}) 不一致"
                ));
            }
        }

        Ok(staged_app.clone())
    }
    .await;

    let _ = tokio::process::Command::new("/usr/bin/hdiutil")
        .args(["detach", "-force"])
        .arg(mount_dir.path())
        .output()
        .await;

    if extract_res.is_err() {
        let _ = fs::remove_dir_all(&staged_app);
    }
    extract_res
}

/// 后台静默下载新版本安装包，并在独立私有暂存目录完成 SHA-256 与平台签名核验。
pub async fn download_and_verify_update(
    check: &UpdateCheckResult,
    target: &str,
    updates_root_override: Option<&Path>,
    site_root_override: Option<&str>,
    cancel_rx: watch::Receiver<bool>,
    on_progress: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    on_verifying: impl FnOnce() + Send,
) -> Result<StagedUpdateArtifact, String> {
    if !check.info.has_update
        || !is_newer_version(&check.info.current_version, &check.info.latest_version)
    {
        return Err("当前已是最新版本，无需升级".into());
    }

    let site_root = site_root_override
        .map(str::to_owned)
        .unwrap_or_else(auth::effective_website_root);
    let updates_root = match updates_root_override {
        Some(p) => p.to_path_buf(),
        None => updates_root_dir()?,
    };
    ensure_private_dir(&updates_root)?;
    cleanup_stale_staging(&updates_root);

    let (expected_sha, expected_size, enriched_fallback) =
        enrich_checksum_from_pinned_manifest(check, target, &site_root).await;

    let staging_dir = updates_root
        .join("staging")
        .join(format!("v{}-{}", check.info.latest_version, target));
    ensure_private_dir(&staging_dir)?;

    let file_name = default_installer_filename(
        &check.info.latest_version,
        target,
        check.file_name.as_deref(),
    );
    let final_path = staging_dir.join(&file_name);
    let part_path = staging_dir.join(format!("{file_name}.part"));

    // 命中已验签本地缓存时直接零流量复用
    let cache_hit = if final_path.is_file() {
        match (&expected_sha, expected_size) {
            (Some(exp_sha), _) => sha256_file(&final_path)
                .ok()
                .is_some_and(|a| a.eq_ignore_ascii_case(exp_sha)),
            (None, Some(exp_size)) if exp_size > 0 => {
                fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0) == exp_size
            }
            _ => false,
        }
    } else {
        false
    };

    if !cache_hit {
        let mut urls: Vec<String> = Vec::new();
        if is_trusted_download_url(&check.download_url, &site_root) {
            urls.push(check.download_url.clone());
        }
        if let Some(fb) = enriched_fallback {
            if is_trusted_download_url(&fb, &site_root) && !urls.contains(&fb) {
                urls.push(fb);
            }
        }
        if urls.is_empty() {
            return Err("未找到通过安全白名单校验的新版安装包下载地址".into());
        }

        let mut errors = Vec::new();
        let mut downloaded_ok = false;

        'sources: for url in &urls {
            if *cancel_rx.borrow() {
                return Err("已取消在线升级下载".into());
            }
            let allow_loopback = is_loopback_url(url);
            if let Err(ssrf_err) = validate_host_ips_not_private(url, allow_loopback).await {
                errors.push(ssrf_err);
                continue;
            }
            let domestic = is_domestic_or_loopback_url(url);
            let source_label = source_label_for_update_url(url);
            let mut modes: Vec<bool> = Vec::with_capacity(2);
            if allow_loopback {
                modes.push(true);
            } else if domestic && has_proxy_env() {
                modes.push(true);
                modes.push(false);
            } else {
                modes.push(false);
                if domestic {
                    modes.push(true);
                }
            }

            for force_direct in modes {
                let client =
                    build_binary_download_client(site_root.clone(), allow_loopback, force_direct)?;
                match download_from_single_url(
                    &client,
                    url,
                    &part_path,
                    expected_size,
                    &source_label,
                    &cancel_rx,
                    &on_progress,
                )
                .await
                {
                    Ok(_) => {
                        downloaded_ok = true;
                        break 'sources;
                    }
                    Err(e) => {
                        if *cancel_rx.borrow() {
                            return Err("已取消在线升级下载".into());
                        }
                        errors.push(format!("[{source_label}] {e}"));
                    }
                }
            }
        }

        if !downloaded_ok {
            return Err(format!("安装包下载失败：{}", errors.join("；")));
        }
    }

    on_verifying();

    let verify_target = if cache_hit { &final_path } else { &part_path };
    let actual_sha = sha256_file(verify_target)
        .map_err(|e| format!("计算已下载安装包 SHA-256 失败: {e}"))?;

    if let Some(exp_sha) = &expected_sha {
        if !actual_sha.eq_ignore_ascii_case(exp_sha) {
            let _ = fs::remove_file(verify_target);
            return Err(format!(
                "安装包完整性校验失败（SHA-256 不匹配，已自动丢弃）：期望 {}...，实际 {}...",
                &exp_sha[..12.min(exp_sha.len())],
                &actual_sha[..12.min(actual_sha.len())]
            ));
        }
    }

    if !cache_hit {
        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        crate::installer::fs_ops::rename_with_retry(&part_path, &final_path)
            .map_err(|e| format!("落盘已校验安装包失败: {e}"))?;
    }

    #[cfg(windows)]
    {
        if let Err(e) = verify_windows_installer_signature(&final_path) {
            let _ = fs::remove_file(&final_path);
            return Err(e);
        }
    }

    let cap = inspect_in_place_capability();
    #[allow(unused_mut)]
    let mut staged_app_path: Option<PathBuf> = None;

    #[cfg(target_os = "macos")]
    if cap.can_apply {
        if let Some(cur_app) = locate_current_macos_app_bundle() {
            staged_app_path = Some(
                extract_and_verify_macos_app(&final_path, &check.info.latest_version, &cur_app)
                    .await?,
            );
        }
    }

    Ok(StagedUpdateArtifact {
        version: check.info.latest_version.clone(),
        target: target.to_owned(),
        installer_path: final_path,
        sha256: actual_sha,
        staged_app_path,
        can_apply_in_place: cap.can_apply,
        in_place_block_reason: cap.reason,
    })
}

/// 零拷贝锚定单个离线文件至本地持久化 SHA-256 组件缓存目录（供 `offline -> thin` 升级保住 600MB 离线库）。
fn anchor_single_file_to_cache(src: &Path, dest: &Path, expected_sha256: &str) -> Result<(), String> {
    if !src.is_file() {
        return Ok(());
    }
    if dest.is_file()
        && sha256_file(dest)
            .ok()
            .is_some_and(|a| a.eq_ignore_ascii_case(expected_sha256))
    {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建组件缓存目录 {} 失败: {e}", parent.display()))?;
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }

    // Windows NTFS：同卷硬链接 O(1) 零拷贝，不修改源文件、不增加双倍占盘
    #[cfg(windows)]
    if fs::hard_link(src, dest).is_ok() {
        return Ok(());
    }

    // macOS APFS：使用 `/bin/cp -c` 执行写时复制克隆，不修改旧 .app 内一字节（保公证签名封条）
    #[cfg(target_os = "macos")]
    if std::process::Command::new("/bin/cp")
        .arg("-c")
        .arg(src)
        .arg(dest)
        .status()
        .is_ok_and(|s| s.success())
    {
        return Ok(());
    }

    // 跨卷或非 COW 文件系统回退为原子流式复制
    let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().unwrap_or_else(|| Path::new(".")))
        .map_err(|e| format!("创建缓存暂存文件失败: {e}"))?;
    let mut reader = fs::File::open(src)
        .map_err(|e| format!("打开离线制品 {} 失败: {e}", src.display()))?;
    std::io::copy(&mut reader, &mut tmp)
        .map_err(|e| format!("复制离线制品至缓存失败: {e}"))?;
    tmp.persist(dest)
        .map_err(|e| format!("落盘离线制品缓存失败: {}", e.error))?;
    Ok(())
}

/// 升级前保护全量离线包（`BundleMode::Offline`）中的已有制品：
/// 零拷贝锚定到 `bundle::downloader::default_cache_dir()` 的内容寻址目录，
/// 即使升级后的新版是 `thin` 瘦安装器，所有未变更组件也能 0 字节秒命中本地缓存。
pub fn anchor_offline_bundle_to_cache(
    bundle: &OfflineBundle,
    cache_root_override: Option<&Path>,
) -> usize {
    if bundle.manifest.mode != BundleMode::Offline || bundle.manifest.stub {
        return 0;
    }
    let cache_root = match cache_root_override {
        Some(p) => p.to_path_buf(),
        None => match bundle::downloader::default_cache_dir() {
            Ok(p) => p,
            Err(_) => return 0,
        },
    };
    let mut anchored = 0usize;
    for (id, artifact) in &bundle.manifest.components {
        if artifact.relative_path.is_empty() || !is_valid_sha256_hex(&artifact.sha256) {
            continue;
        }
        let Ok(src_main) = bundle.artifact_path(*id) else {
            continue;
        };
        let entry_dir = cache_root.join(artifact.sha256.to_ascii_lowercase());
        let dest_main = entry_dir.join(artifact.effective_filename());
        if anchor_single_file_to_cache(&src_main, &dest_main, &artifact.sha256).is_ok() {
            anchored += 1;
        }
        for comp in &artifact.companions {
            if comp.relative_path.is_empty() || !is_valid_sha256_hex(&comp.sha256) {
                continue;
            }
            let src_comp = comp
                .relative_path
                .split(['/', '\\'])
                .filter(|s| !s.is_empty())
                .fold(bundle.root.clone(), |acc, seg| acc.join(seg));
            let dest_comp = entry_dir.join(&comp.filename);
            let _ = anchor_single_file_to_cache(&src_comp, &dest_comp, &comp.sha256);
        }
    }
    anchored
}

/// 校验并执行已暂存的新版安装器交接重启。
pub fn apply_staged_update_and_prepare_restart(
    staged: &StagedUpdateArtifact,
    current_version: &str,
    bundle: &OfflineBundle,
) -> Result<ApplyUpdateOutcome, String> {
    if !staged.installer_path.is_file() {
        return Err("已下载的新版安装包不存在，请重新下载".into());
    }
    // 执行前最后一次闭句柄 SHA-256 复核，防暂存期 TOCTOU 篡改
    let actual_sha = sha256_file(&staged.installer_path)
        .map_err(|e| format!("复核新版安装包完整性失败: {e}"))?;
    if !actual_sha.eq_ignore_ascii_case(&staged.sha256) {
        return Err("安装包在等待重启期间校验异常，已拦截执行，请重新下载".into());
    }

    let _ = anchor_offline_bundle_to_cache(bundle, None);

    let updates_root = updates_root_dir()?;
    ensure_private_dir(&updates_root)?;

    let handoff = UpdateHandoff {
        old_pid: std::process::id(),
        from_version: current_version.to_owned(),
        target_version: staged.version.clone(),
        created_at_ms: now_ms(),
    };

    #[cfg(windows)]
    {
        if staged.can_apply_in_place {
            return apply_windows_silent_nsis(staged, &updates_root, &handoff);
        }
        open_local_installer_fallback(&staged.installer_path)
    }

    #[cfg(target_os = "macos")]
    {
        if staged.can_apply_in_place {
            if let (Some(cur_app), Some(new_app)) = (
                locate_current_macos_app_bundle(),
                staged.staged_app_path.as_ref(),
            ) {
                if new_app.is_dir() {
                    return apply_macos_atomic_swap(
                        &cur_app,
                        new_app,
                        &staged.installer_path,
                        &updates_root,
                        &handoff,
                    );
                }
            }
        }
        open_local_installer_fallback(&staged.installer_path)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = handoff;
        open_local_installer_fallback(&staged.installer_path)
    }
}

#[cfg(windows)]
fn apply_windows_silent_nsis(
    staged: &StagedUpdateArtifact,
    updates_root: &Path,
    handoff: &UpdateHandoff,
) -> Result<ApplyUpdateOutcome, String> {
    let cur_exe = std::env::current_exe()
        .map_err(|e| format!("无法定位当前程序路径: {e}"))?;
    let inst_dir = cur_exe
        .parent()
        .ok_or_else(|| "无法定位当前程序安装目录".to_string())?;
    let clean_inst_dir = bundle::strip_windows_verbatim_prefix(inst_dir);

    write_handoff(updates_root, handoff)?;
    crate::installer::fs_ops::atomic_write_bytes(
        &relaunch_flag_path(updates_root),
        format!("{}\n", handoff.target_version).as_bytes(),
        crate::installer::fs_ops::WriteOptions::preserve_or_default(0o644),
    )
    .map_err(|e| format!("写入静默重启标记失败: {e}"))?;

    // NSIS 语法红线：/D= 必须是最后一个参数且绝对不加引号（哪怕路径包含空格）。
    // 使用 std::os::windows::process::CommandExt::raw_arg 精准透传 /D=<path> 防止 Rust 自动补引号！
    use std::os::windows::process::CommandExt;
    let inst_dir_str = clean_inst_dir.to_string_lossy();
    let mut cmd = std::process::Command::new(&staged.installer_path);
    cmd.arg("/S").raw_arg(format!("/D={inst_dir_str}"));

    if let Err(err) = cmd.spawn() {
        let _ = fs::remove_file(relaunch_flag_path(updates_root));
        let _ = fs::remove_file(handoff_file_path(updates_root));
        return Err(format!("拉起新版静默升级程序失败: {err}"));
    }

    Ok(ApplyUpdateOutcome::ExitNow)
}

#[cfg(target_os = "macos")]
fn apply_macos_atomic_swap(
    cur_app: &Path,
    new_app: &Path,
    dmg_path: &Path,
    updates_root: &Path,
    handoff: &UpdateHandoff,
) -> Result<ApplyUpdateOutcome, String> {
    let app_parent = cur_app
        .parent()
        .ok_or_else(|| "无法定位 .app 父目录".to_string())?;
    let bak_app = app_parent.join(format!(
        ".Token Matrix.backup-{}-{}.app",
        std::process::id(),
        now_ms()
    ));

    write_handoff(updates_root, handoff)?;
    let health_file = swap_health_file_path(updates_root);
    crate::installer::fs_ops::atomic_write_bytes(
        &health_file,
        format!("{}\n", handoff.target_version).as_bytes(),
        crate::installer::fs_ops::WriteOptions::preserve_or_default(0o644),
    )
    .map_err(|e| format!("写入升级健康签收文件失败: {e}"))?;

    // 纯位置参数传递路径（零命令拼接注入）：
    // $1=old_pid $2=cur_app $3=new_app $4=bak_app $5=health_file $6=dmg_path
    // 1. 等待旧进程退出（最多 12s）
    // 2. 同目录原子交换（保留 .bak 备份），清除 quarantine 并 open -n 拉起新版
    // 3. 在 10s 窗口内等待新版 setup() 删除 health_file 签收；签收则清 .bak 与 dmg，崩溃未签收则回滚 .bak 并重拉旧版
    let helper_script = r#"
OLD_PID="$1"
CUR_APP="$2"
NEW_APP="$3"
BAK_APP="$4"
HEALTH_FILE="$5"
DMG_PATH="$6"

i=0
while [ "$i" -lt 120 ]; do
  if ! /bin/kill -0 "$OLD_PID" 2>/dev/null; then
    break
  fi
  /bin/sleep 0.1
  i=$((i + 1))
done

/bin/rm -rf "$BAK_APP" 2>/dev/null || true
if ! /bin/mv "$CUR_APP" "$BAK_APP"; then
  /bin/rm -rf "$NEW_APP" "$HEALTH_FILE" 2>/dev/null || true
  exit 1
fi
if ! /bin/mv "$NEW_APP" "$CUR_APP"; then
  /bin/mv "$BAK_APP" "$CUR_APP" 2>/dev/null || true
  /bin/rm -f "$HEALTH_FILE" 2>/dev/null || true
  exit 1
fi

/usr/bin/xattr -dr com.apple.quarantine "$CUR_APP" 2>/dev/null || true
/usr/bin/open -n "$CUR_APP"

j=0
while [ "$j" -lt 50 ]; do
  if [ ! -e "$HEALTH_FILE" ]; then
    /bin/rm -rf "$BAK_APP" "$DMG_PATH" 2>/dev/null || true
    exit 0
  fi
  /bin/sleep 0.2
  j=$((j + 1))
done

# 若 10 秒内新版未能完成启动签收，自动将旧版原子换回并重新打开，杜绝升级变砖
if [ -e "$HEALTH_FILE" ] && [ -d "$BAK_APP" ]; then
  /bin/rm -rf "$CUR_APP" 2>/dev/null || true
  /bin/mv "$BAK_APP" "$CUR_APP" 2>/dev/null || true
  /bin/rm -f "$HEALTH_FILE" 2>/dev/null || true
  /usr/bin/open -n "$CUR_APP" 2>/dev/null || true
fi
"#;

    let spawn_res = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(helper_script)
        .arg("tm-updater-swap")
        .arg(handoff.old_pid.to_string())
        .arg(cur_app)
        .arg(new_app)
        .arg(&bak_app)
        .arg(&health_file)
        .arg(dmg_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    if let Err(err) = spawn_res {
        let _ = fs::remove_file(&health_file);
        let _ = fs::remove_file(handoff_file_path(updates_root));
        return Err(format!("启动 macOS 原地更新切换器失败: {err}"));
    }

    Ok(ApplyUpdateOutcome::ExitNow)
}

fn open_local_installer_fallback(path: &Path) -> Result<ApplyUpdateOutcome, String> {
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("/usr/bin/open")
        .arg(path)
        .status();

    #[cfg(windows)]
    let status = std::process::Command::new("explorer.exe")
        .arg(path)
        .status();

    #[cfg(not(any(windows, target_os = "macos")))]
    let status = std::process::Command::new("xdg-open")
        .arg(path.parent().unwrap_or(path))
        .status();

    match status {
        Ok(s) if s.success() => {
            #[cfg(target_os = "linux")]
            let message = {
                let fname = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("token-matrix-setup.deb");
                format!("已打开已校验的新版安装包目录，可在终端执行 sudo apt install ./{fname} 完成升级")
            };
            #[cfg(not(target_os = "linux"))]
            let message = "已打开校验通过的本地新版安装包，请按提示完成替换".to_owned();
            Ok(ApplyUpdateOutcome::OpenedInstaller { message })
        }
        Ok(s) => Err(format!("打开本地安装包返回异常退出码 {:?}", s.code())),
        Err(e) => Err(format!("打开本地安装包失败: {e}")),
    }
}

/// 仅供单测/诊断使用的 SHA-256 辅助函数。
#[cfg(test)]
fn sha256_bytes(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{BundleManifest, BundledArtifact, ComponentId};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn semver_comparison_detects_newer_stable_versions_and_skips_prereleases() {
        assert!(is_newer_version("0.3.2", "0.3.3"));
        assert!(is_newer_version("v0.3.2", "v0.4.0"));
        assert!(is_newer_version("0.3.2", "1.0.0"));
        assert!(!is_newer_version("0.3.2", "0.3.2"));
        assert!(!is_newer_version("0.3.2", "0.3.1"));
        assert!(!is_newer_version("0.3.2", "0.4.0-rc.1"));
        assert!(is_newer_version("0.4.0-rc.1", "0.4.0"));
        assert!(!is_newer_version("invalid", "0.3.3"));
        assert!(!is_newer_version("0.3.2", "not-a-version"));
    }

    #[test]
    fn trusted_download_url_whitelist_blocks_arbitrary_hosts_and_traversal() {
        let site = "https://www.token-matrix.com";
        assert!(is_trusted_download_url(
            "https://www.token-matrix.com/api/downloads/file/matrix-setup/windows/x64",
            site
        ));
        assert!(is_trusted_download_url(
            "https://www.token-matrix.com/downloads/matrix-setup/0.5.7/matrix-setup-0.5.7-windows-x64.exe",
            site
        ));
        assert!(is_trusted_download_url("https://www.token-matrix.com", site));
        assert!(is_trusted_download_url(
            "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.3.3/token-matrix-setup-0.3.3-windows-x64.exe",
            site
        ));
        assert!(is_trusted_download_url(
            "https://bucket.oss-cn-shanghai.aliyuncs.com/installers/setup.exe",
            site
        ));

        assert!(!is_trusted_download_url("https://www.token-matrix.com/admin", site));
        assert!(!is_trusted_download_url("https://evil.example/setup.exe", site));
        assert!(!is_trusted_download_url(
            "https://github.com/evil/repo/releases/download/v1.0.0/malware.exe",
            site
        ));
        assert!(!is_trusted_download_url(
            "https://www.token-matrix.com/api/downloads/file/../../admin",
            site
        ));
        assert!(!is_trusted_download_url("file:///etc/passwd", site));
    }

    #[test]
    fn binary_redirect_and_ssrf_ip_guards_block_untrusted_and_private_targets() {
        let site = "https://www.token-matrix.com";
        let cos = reqwest::Url::parse(
            "https://bucket-12345.cos.ap-shanghai.myqcloud.com/releases/setup.exe",
        )
        .unwrap();
        assert!(is_trusted_binary_redirect_url(&cos, site, false));

        let oss = reqwest::Url::parse(
            "https://bucket.oss-cn-shanghai.aliyuncs.com/releases/setup.exe",
        )
        .unwrap();
        assert!(is_trusted_binary_redirect_url(&oss, site, false));

        let http_downgrade = reqwest::Url::parse(
            "http://bucket-12345.cos.ap-shanghai.myqcloud.com/releases/setup.exe",
        )
        .unwrap();
        assert!(!is_trusted_binary_redirect_url(&http_downgrade, site, false));

        let evil = reqwest::Url::parse("https://evil.example/setup.exe").unwrap();
        assert!(!is_trusted_binary_redirect_url(&evil, site, false));

        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(is_private_or_reserved_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn parses_website_downloads_and_matches_target_file() {
        let valid_sha = "a".repeat(64);
        let body = format!(
            r#"{{
          "clients": [{{
            "id": "matrix-setup",
            "version": "0.3.5",
            "publishedAt": "2026-12-14T08:00:00Z",
            "files": [
              {{
                "os": "windows",
                "arch": "x64",
                "format": "exe",
                "url": "/api/downloads/file/matrix-setup/windows/x64",
                "size": 4561058,
                "sha256": "{valid_sha}",
                "note": "如出现 SmartScreen，点更多信息仍要运行。"
              }},
              {{
                "os": "macos",
                "arch": "arm64",
                "format": "dmg",
                "url": "/api/downloads/file/matrix-setup/macos/arm64",
                "size": 4337143
              }}
            ]
          }}]
        }}"#
        );

        let res = parse_website_downloads_response(
            body.as_bytes(),
            "0.3.2",
            "windows-x64",
            "https://www.token-matrix.com",
        )
        .unwrap();
        assert!(res.info.has_update);
        assert_eq!(res.info.current_version, "0.3.2");
        assert_eq!(res.info.latest_version, "0.3.5");
        assert_eq!(res.info.file_size, Some(4561058));
        assert_eq!(res.sha256.as_deref(), Some(valid_sha.as_str()));
        assert_eq!(
            res.info.install_note.as_deref(),
            Some("如出现 SmartScreen，点更多信息仍要运行。")
        );
        assert_eq!(res.info.source, "website");
        assert_eq!(
            res.download_url,
            "https://www.token-matrix.com/api/downloads/file/matrix-setup/windows/x64"
        );
    }

    #[test]
    fn rejects_untrusted_file_url_from_website_and_falls_back_to_safe_default() {
        let body = br#"{
          "clients": [{
            "id": "matrix-setup",
            "version": "0.3.5",
            "files": [{
              "os": "windows",
              "arch": "x64",
              "url": "https://evil.example/payload.exe"
            }]
          }]
        }"#;

        let res = parse_website_downloads_response(
            body,
            "0.3.2",
            "windows-x64",
            "https://www.token-matrix.com",
        )
        .unwrap();
        assert_eq!(
            res.download_url,
            "https://www.token-matrix.com/api/downloads/file/matrix-setup/windows/x64"
        );
    }

    #[test]
    fn parses_github_manifest_and_skips_prerelease() {
        let sha = "b".repeat(64);
        let stable_body = format!(
            r#"{{
          "schemaVersion": 1,
          "version": "0.4.0",
          "prerelease": false,
          "publishedAt": "2026-12-15T00:00:00Z",
          "packages": {{
            "macos-arm64": {{
              "size": 4400000,
              "sha256": "{sha}",
              "downloadUrl": "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.4.0/token-matrix-setup-0.4.0-macos-arm64.dmg"
            }}
          }}
        }}"#
        );
        let res = parse_github_release_manifest(
            stable_body.as_bytes(),
            "0.3.2",
            "macos-arm64",
            "https://www.token-matrix.com",
        )
        .unwrap();
        assert!(res.info.has_update);
        assert_eq!(res.info.latest_version, "0.4.0");
        assert_eq!(res.info.source, "github");
        assert_eq!(res.sha256.as_deref(), Some(sha.as_str()));
        assert!(res
            .download_url
            .ends_with("token-matrix-setup-0.4.0-macos-arm64.dmg"));

        let pre_body = br#"{"version":"0.4.1-rc.1","prerelease":true,"packages":{}}"#;
        assert!(parse_github_release_manifest(
            pre_body,
            "0.3.2",
            "macos-arm64",
            "https://www.token-matrix.com"
        )
        .is_err());
    }

    async fn serve_once(status: u16, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    async fn serve_binary(payload: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let range_start = req_str
                    .lines()
                    .find_map(|l| {
                        let lower = l.to_ascii_lowercase();
                        let rest = lower.strip_prefix("range: bytes=")?;
                        rest.split('-').next()?.trim().parse::<usize>().ok()
                    });

                if let Some(start) = range_start.filter(|&s| s < payload.len()) {
                    let slice = &payload[start..];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        slice.len(),
                        start,
                        payload.len() - 1,
                        payload.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&payload).await;
                }
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn respects_website_pinned_version_without_falling_back_to_github() {
        let site_body = r#"{"clients":[{"id":"matrix-setup","version":"0.3.1","files":[]}]}"#;
        let gh_body = r#"{"version":"0.5.0","prerelease":false,"packages":{}}"#;
        let site_base = serve_once(200, site_body).await;
        let gh_base = serve_once(200, gh_body).await;
        let gh_url = format!("{gh_base}/release-manifest.json");

        let res = check_latest_version_with_bases("0.3.2", "windows-x64", &site_base, Some(&gh_url))
            .await
            .unwrap();
        assert!(!res.info.has_update);
        assert_eq!(res.info.latest_version, "0.3.1");
        assert_eq!(res.info.source, "website");
    }

    #[tokio::test]
    async fn falls_back_to_github_manifest_when_website_returns_500() {
        let gh_body = r#"{
          "version": "0.3.9",
          "prerelease": false,
          "packages": {
            "windows-x64": {
              "size": 4600000,
              "downloadUrl": "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.3.9/token-matrix-setup-0.3.9-windows-x64.exe"
            }
          }
        }"#;
        let site_base = serve_once(500, r#"{"error":true}"#).await;
        let gh_base = serve_once(200, gh_body).await;
        let gh_url = format!("{gh_base}/release-manifest.json");

        let res = check_latest_version_with_bases("0.3.2", "windows-x64", &site_base, Some(&gh_url))
            .await
            .unwrap();
        assert!(res.info.has_update);
        assert_eq!(res.info.latest_version, "0.3.9");
        assert_eq!(res.info.source, "github");
        assert!(res
            .download_url
            .ends_with("token-matrix-setup-0.3.9-windows-x64.exe"));
    }

    #[tokio::test]
    async fn downloads_resumes_and_verifies_sha256_and_rejects_tampered_installer() {
        let payload = b"FAKE-INSTALLER-BINARY-PAYLOAD-0123456789-ABCDEF".repeat(256);
        let good_sha = sha256_bytes(&payload);
        let site_base = serve_binary(payload.clone()).await;
        let updates_dir = TempDir::new().unwrap();

        // 预先写入前半段 .part 测试 Range 断点续传
        let staging_dir = updates_dir.path().join("staging/v0.6.0-windows-x64");
        fs::create_dir_all(&staging_dir).unwrap();
        let part_file = staging_dir.join("token-matrix-setup-0.6.0-windows-x64.exe.part");
        fs::write(&part_file, &payload[..512]).unwrap();

        let check = UpdateCheckResult {
            info: UpdateInfo {
                current_version: "0.5.6".into(),
                latest_version: "0.6.0".into(),
                has_update: true,
                published_at: None,
                file_size: Some(payload.len() as u64),
                install_note: None,
                source: "website".into(),
                sha256: Some(good_sha.clone()),
            },
            download_url: format!("{site_base}/api/downloads/file/matrix-setup/windows/x64"),
            fallback_download_url: None,
            sha256: Some(good_sha.clone()),
            file_name: None,
        };

        let progress_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&progress_hits);
        let (_tx, rx) = watch::channel(false);
        let staged = download_and_verify_update(
            &check,
            "windows-x64",
            Some(updates_dir.path()),
            Some(&site_base),
            rx,
            Arc::new(move |_| {
                hits_clone.fetch_add(1, Ordering::Relaxed);
            }),
            || {},
        )
        .await
        .unwrap();

        assert_eq!(staged.sha256, good_sha);
        assert!(staged.installer_path.is_file());
        assert_eq!(fs::read(&staged.installer_path).unwrap(), payload);
        assert!(progress_hits.load(Ordering::Relaxed) >= 1);

        // 篡改预期摘要应强制拒收并丢弃已下载文件
        let bad_dir = TempDir::new().unwrap();
        let bad_sha = "f".repeat(64);
        let mut bad_check = check.clone();
        bad_check.sha256 = Some(bad_sha.clone());
        bad_check.info.sha256 = Some(bad_sha);
        let (_tx2, rx2) = watch::channel(false);
        let err = download_and_verify_update(
            &bad_check,
            "windows-x64",
            Some(bad_dir.path()),
            Some(&site_base),
            rx2,
            Arc::new(|_| {}),
            || {},
        )
        .await
        .unwrap_err();
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
    }

    #[test]
    fn handoff_roundtrip_and_post_upgrade_acknowledgement_cleans_health_file() {
        let dir = TempDir::new().unwrap();
        let handoff = UpdateHandoff {
            old_pid: 424242,
            from_version: "0.5.6".into(),
            target_version: "0.5.7".into(),
            created_at_ms: now_ms(),
        };
        write_handoff(dir.path(), &handoff).unwrap();
        fs::write(swap_health_file_path(dir.path()), "0.5.7").unwrap();
        fs::write(relaunch_flag_path(dir.path()), "0.5.7").unwrap();

        let acked = acknowledge_post_upgrade_startup_in(dir.path(), "0.5.7").unwrap();
        assert_eq!(acked.from_version, "0.5.6");
        assert_eq!(acked.target_version, "0.5.7");
        assert!(!swap_health_file_path(dir.path()).exists());
        assert!(!relaunch_flag_path(dir.path()).exists());
        assert!(!handoff_file_path(dir.path()).exists());

        // 若新进程仍是旧版本（如回滚后），不视为升级成功
        write_handoff(dir.path(), &handoff).unwrap();
        assert!(acknowledge_post_upgrade_startup_in(dir.path(), "0.5.6").is_none());
    }

    #[test]
    fn offline_bundle_anchors_verified_artifacts_into_component_cache() {
        let root = TempDir::new().unwrap();
        let cache = TempDir::new().unwrap();
        let payload_dir = root.path().join("payload/codex");
        fs::create_dir_all(&payload_dir).unwrap();
        let bin_bytes = b"codex-offline-binary";
        let sha = sha256_bytes(bin_bytes);
        fs::write(payload_dir.join("codex"), bin_bytes).unwrap();

        let mut comps = BTreeMap::new();
        comps.insert(
            ComponentId::Codex,
            BundledArtifact {
                id: "codex".into(),
                title: "Codex CLI".into(),
                kind: "cli".into(),
                version: "0.177.3".into(),
                minimum_version: "0.177.0".into(),
                format: "binary".into(),
                relative_path: "payload/codex/codex".into(),
                filename: "codex".into(),
                sha256: sha.clone(),
                size: bin_bytes.len() as u64,
                compression: String::new(),
                compressed_sha256: String::new(),
                compressed_size: 0,
                upstream_url: String::new(),
                companions: Vec::new(),
            },
        );
        let offline = OfflineBundle {
            root: root.path().to_path_buf(),
            manifest: BundleManifest {
                schema_version: 1,
                target: "macos-arm64".into(),
                mode: BundleMode::Offline,
                stub: false,
                download_base_url: None,
                components: comps,
            },
        };

        let count = anchor_offline_bundle_to_cache(&offline, Some(cache.path()));
        assert_eq!(count, 1);
        let cached = cache.path().join(&sha).join("codex");
        assert!(cached.is_file());
        assert_eq!(fs::read(&cached).unwrap(), bin_bytes);
    }
}
