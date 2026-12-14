//! 安装器打开后自动版本检查与安全升级下载模块
//!
//! 职责：
//! 1. 启动时异步查询 C 端官网 `GET /api/downloads` 获取当前后台生效的安装器版本与平台直链；
//!    （国内网络若本机存在异常系统代理自动切换直连重试；仅在官网接口不可达时回退至 GitHub Release 清单，
//!    若官网已返回有效版本则严格以官网为准，确保后台灰度/回滚锁定版本策略不被绕过）。
//! 2. 使用 SemVer 精确比对当前安装器版本（`CARGO_PKG_VERSION`）与远端版本，仅当存在更新的正式版时推荐升级。
//! 3. 所有待打开的下载链接均经过可信域名与路径白名单校验，前端无法传入任意外部 URL。

use crate::auth;
use crate::bundle::host_target;
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BODY_BYTES: usize = 256 * 1024;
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckResult {
    pub info: UpdateInfo,
    pub download_url: String,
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
    size: Option<u64>,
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

/// 纯函数：判断远端版本是否严格高于当前版本。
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
        if parsed.scheme() == site.scheme()
            && parsed.host_str() == site.host_str()
            && parsed.port_or_known_default() == site.port_or_known_default()
        {
            if path.is_empty() || path == "/" || path.starts_with("/api/downloads/file/") {
                return true;
            }
        }
    }

    if parsed.scheme() == "https" && parsed.host_str() == Some("github.com") {
        let prefix = format!("/{GITHUB_REPO}/releases/");
        if path.starts_with(&prefix) {
            return true;
        }
    }

    false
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

    if let Some(file) = matched_file {
        file_size = file.size;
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
        },
        download_url,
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
    if let Some(pkg) = doc.packages.get(&effective_target) {
        file_size = pkg.size;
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
        },
        download_url,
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

/// 使用系统默认浏览器打开已校验可信的新版安装包下载地址。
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

#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(is_trusted_download_url("https://www.token-matrix.com", site));
        assert!(is_trusted_download_url(
            "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.3.3/token-matrix-setup-0.3.3-windows-x64.exe",
            site
        ));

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
    fn parses_website_downloads_and_matches_target_file() {
        let body = r#"{
          "clients": [{
            "id": "matrix-setup",
            "version": "0.3.5",
            "publishedAt": "2026-12-14T08:00:00Z",
            "files": [
              {
                "os": "windows",
                "arch": "x64",
                "format": "exe",
                "url": "/api/downloads/file/matrix-setup/windows/x64",
                "size": 4561058,
                "note": "如出现 SmartScreen，点更多信息仍要运行。"
              },
              {
                "os": "macos",
                "arch": "arm64",
                "format": "dmg",
                "url": "/api/downloads/file/matrix-setup/macos/arm64",
                "size": 4337143
              }
            ]
          }]
        }"#.as_bytes();


        let res = parse_website_downloads_response(
            body,
            "0.3.2",
            "windows-x64",
            "https://www.token-matrix.com",
        )
        .unwrap();
        assert!(res.info.has_update);
        assert_eq!(res.info.current_version, "0.3.2");
        assert_eq!(res.info.latest_version, "0.3.5");
        assert_eq!(res.info.file_size, Some(4561058));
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
        let stable_body = br#"{
          "schemaVersion": 1,
          "version": "0.4.0",
          "prerelease": false,
          "publishedAt": "2026-12-15T00:00:00Z",
          "packages": {
            "macos-arm64": {
              "size": 4400000,
              "downloadUrl": "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.4.0/token-matrix-setup-0.4.0-macos-arm64.dmg"
            }
          }
        }"#;
        let res = parse_github_release_manifest(
            stable_body,
            "0.3.2",
            "macos-arm64",
            "https://www.token-matrix.com",
        )
        .unwrap();
        assert!(res.info.has_update);
        assert_eq!(res.info.latest_version, "0.4.0");
        assert_eq!(res.info.source, "github");
        assert!(res.download_url.ends_with("token-matrix-setup-0.4.0-macos-arm64.dmg"));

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
        assert!(res.download_url.ends_with("token-matrix-setup-0.3.9-windows-x64.exe"));
    }
}
