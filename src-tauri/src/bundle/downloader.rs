//! 瘦安装器按需组件高速下载器：
//! - 持久化本地 SHA-256 校验缓存（重跑/升级命中即 0 字节网络流量）
//! - 多源自动回退：国内加速分发网关（动态短时效 COS 预签名） -> 备用 CDN -> 官方上游
//! - 大文件 (>= 4 MiB) 支持 4 路并发 Range 分片加速；支持单流 Range 断点续传
//! - 下载流 SHA-256 校验 + 纯 Rust 流式 gzip 解压 + 解压后最终二进制 SHA-256 双重零信任校验
//! - 自动协同拉取并校验伴随运行库（如 Codex `codex-code-mode-host` / Windows 沙箱工具）

use crate::bundle::{sha256_file, BundleManifest, BundledArtifact, ComponentId};
use flate2::read::GzDecoder;
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, RANGE};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_DOWNLOAD_BASE_URL: &str = "https://www.token-matrix.com";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(180);
const PARALLEL_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const PARALLEL_WORKERS: usize = 4;

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub source_label: String,
    pub phase: &'static str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteTargetComponents {
    components: BTreeMap<String, RemoteComponentEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteComponentEntry {
    #[serde(default)]
    version: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    compression: String,
    #[serde(default)]
    compressed_sha256: String,
    #[serde(default)]
    compressed_size: u64,
    #[serde(default)]
    urls: Vec<String>,
}

#[derive(Debug, Clone)]
struct ResolvedSource {
    url: String,
    label: String,
    compression: String,
    expected_wire_sha256: String,
    expected_wire_size: u64,
}

#[derive(Debug, Clone)]
struct FileDownloadSpec {
    remote_key: String,
    display_name: String,
    filename: String,
    expected_sha256: String,
    expected_size: u64,
    compressed_sha256: String,
    compressed_size: u64,
    upstream_url: String,
    make_executable: bool,
    allow_archive_upstream: bool,
}

impl FileDownloadSpec {
    fn wire_size_hint(&self) -> u64 {
        if self.compressed_size > 0 {
            self.compressed_size
        } else {
            self.expected_size
        }
    }
}

pub fn default_cache_dir() -> Result<PathBuf, String> {
    if let Ok(custom) = std::env::var("TOKEN_MATRIX_COMPONENT_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let base = dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir);
    Ok(base.join("token-matrix-setup").join("components"))
}

pub fn effective_download_base_url(manifest: &BundleManifest) -> String {
    if let Ok(raw) = std::env::var("TOKEN_MATRIX_DOWNLOAD_BASE_URL") {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return trimmed.to_owned();
        }
    }
    if let Some(configured) = option_env!("MATRIX_SETUP_DOWNLOAD_BASE_URL") {
        let trimmed = configured.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Some(from_manifest) = &manifest.download_base_url {
        let trimmed = from_manifest.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    DEFAULT_DOWNLOAD_BASE_URL.to_owned()
}

fn build_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("matrix-setup/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("初始化组件下载客户端失败: {e}"))
}

/// 直连客户端（绕过残留或异常的系统代理），用于在代理不可用时直连国内官网与 COS 加速节点。
fn build_direct_client() -> Result<Client, String> {
    Client::builder()
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("matrix-setup/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("初始化直连下载客户端失败: {e}"))
}

fn is_domestic_mirror_url(url: &str) -> bool {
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
        || lower == "127.0.0.1"
        || lower == "localhost"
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

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn source_label_for_url(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            if host.contains(".myqcloud.com") || url.contains("/api/downloads/component/") {
                return "国内加速节点".into();
            }
            if host.contains("cloudfront.net") {
                return "全球 CDN 兜底节点".into();
            }
            if host.contains("github.com") || host.contains("githubusercontent.com") {
                return "GitHub 上游源".into();
            }
            return host.to_owned();
        }
    }
    "加速源".into()
}

async fn fetch_remote_components(
    client: &Client,
    direct_client: &Client,
    manifest: &BundleManifest,
) -> Option<RemoteTargetComponents> {
    let base_url = effective_download_base_url(manifest);
    let api_url = format!("{base_url}/api/downloads/components/{}", manifest.target);

    // 国内官网清单：若本机配置了代理但代理连国内异常，自动回退直连，确保国内网络 100% 畅通
    let mut attempts: Vec<&Client> = Vec::with_capacity(2);
    if is_domestic_mirror_url(&api_url) && has_proxy_env() {
        attempts.push(direct_client);
        attempts.push(client);
    } else {
        attempts.push(client);
        if is_domestic_mirror_url(&api_url) {
            attempts.push(direct_client);
        }
    }

    for cli in attempts {
        if let Ok(resp) = cli.get(&api_url).timeout(MANIFEST_TIMEOUT).send().await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<RemoteTargetComponents>().await {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

/// 面向支持追踪最新版本的组件（当前用于 Orca）：
/// 向国内官网组件清单查询是否存在更新的已验签版本；若远端版本严格高于本地内置清单版本，
/// 则返回带有最新 `version`、`sha256`、`size` 的制品元数据，以便始终安装并使用最新 Orca。
pub async fn resolve_latest_remote_artifact(
    manifest: &BundleManifest,
    id: ComponentId,
    current: &BundledArtifact,
) -> Option<BundledArtifact> {
    let client = build_client().ok()?;
    let direct_client = build_direct_client().ok()?;
    let remote = fetch_remote_components(&client, &direct_client, manifest).await?;
    let entry = remote.components.get(id.as_str())?;
    select_newer_remote_artifact(current, entry)
}

fn select_newer_remote_artifact(
    current: &BundledArtifact,
    remote_entry: &RemoteComponentEntry,
) -> Option<BundledArtifact> {
    if !is_valid_sha256_hex(&remote_entry.sha256) {
        return None;
    }
    let has_valid_url = remote_entry
        .urls
        .iter()
        .any(|u| u.starts_with("https://") || u.starts_with("http://"));
    if !has_valid_url {
        return None;
    }
    let remote_ver = crate::installer::desktop::parse_normalized_semver(&remote_entry.version)?;
    let current_ver = crate::installer::desktop::parse_normalized_semver(&current.version)?;
    if remote_ver.cmp_precedence(&current_ver).is_le() {
        return None;
    }

    let mut updated = current.clone();
    updated.version = remote_entry.version.trim().to_owned();
    updated.minimum_version = updated.version.clone();
    updated.relative_path.clear();
    if !remote_entry.filename.trim().is_empty() {
        updated.filename = remote_entry.filename.trim().to_owned();
    }
    updated.sha256 = remote_entry.sha256.to_ascii_lowercase();
    if remote_entry.size > 0 {
        updated.size = remote_entry.size;
    }
    updated.compression = if remote_entry.compression == "gzip" {
        "gzip".into()
    } else {
        "none".into()
    };
    updated.compressed_sha256 = if is_valid_sha256_hex(&remote_entry.compressed_sha256) {
        remote_entry.compressed_sha256.to_ascii_lowercase()
    } else {
        updated.sha256.clone()
    };
    updated.compressed_size = if remote_entry.compressed_size > 0 {
        remote_entry.compressed_size
    } else {
        updated.size
    };
    // 远端新版不沿用旧版本的海外 upstream_url，确保严格走国内加速通道与对应版本源
    updated.upstream_url.clear();
    Some(updated)
}

fn resolve_sources_for_spec(
    remote: Option<&RemoteTargetComponents>,
    spec: &FileDownloadSpec,
) -> Vec<ResolvedSource> {
    let mut sources = Vec::new();

    if let Some(entry) = remote.and_then(|r| r.components.get(&spec.remote_key)) {
        // 仅采信与安装包清单最终制品 SHA-256 完全一致的远端加速源，防供应链降级/篡改
        if entry.sha256.is_empty() || entry.sha256.eq_ignore_ascii_case(&spec.expected_sha256) {
            let comp = if entry.compression == "gzip" {
                "gzip".to_owned()
            } else {
                "none".to_owned()
            };
            let wire_sha = if !entry.compressed_sha256.is_empty() {
                entry.compressed_sha256.clone()
            } else if comp == "gzip" && !spec.compressed_sha256.is_empty() {
                spec.compressed_sha256.clone()
            } else {
                spec.expected_sha256.clone()
            };
            let wire_size = if entry.compressed_size > 0 {
                entry.compressed_size
            } else if spec.compressed_size > 0 {
                spec.compressed_size
            } else {
                spec.expected_size
            };
            for url in &entry.urls {
                if (url.starts_with("https://") || url.starts_with("http://"))
                    && !sources.iter().any(|s: &ResolvedSource| s.url == *url)
                {
                    let label = if url.contains("/api/downloads/component/") {
                        "国内 COS 加速通道".into()
                    } else {
                        source_label_for_url(url)
                    };
                    sources.push(ResolvedSource {
                        url: url.clone(),
                        label,
                        compression: comp.clone(),
                        expected_wire_sha256: wire_sha.clone(),
                        expected_wire_size: wire_size,
                    });
                }
            }
        }
    }

    // 若清单本身提供了直接的原始上游 URL（直接二进制、桌面安装包，或整包透传的 codex_package .tar.gz）
    if !spec.upstream_url.is_empty()
        && (spec.allow_archive_upstream
            || (!spec.upstream_url.ends_with(".tar.gz") && !spec.upstream_url.ends_with(".zip")))
        && !sources.iter().any(|s| s.url == spec.upstream_url)
    {
        sources.push(ResolvedSource {
            url: spec.upstream_url.clone(),
            label: source_label_for_url(&spec.upstream_url),
            compression: "none".into(),
            expected_wire_sha256: spec.expected_sha256.clone(),
            expected_wire_size: spec.expected_size,
        });
    }

    sources
}

async fn probe_range_support(
    client: &Client,
    url: &str,
) -> Result<(String, Option<u64>, bool), String> {
    let res = client
        .head(url)
        .timeout(MANIFEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("探测下载源失败: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("下载源响应异常: HTTP {}", res.status().as_u16()));
    }
    let final_url = res.url().to_string();
    let len = res
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0);
    let accepts_ranges = res
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
    Ok((final_url, len, accepts_ranges))
}

async fn download_parallel_ranges(
    client: &Client,
    direct_url: &str,
    total_bytes: u64,
    dest_part: &Path,
    source_label: &str,
    on_progress: Arc<dyn Fn(DownloadProgress) + Send + Sync>,
) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest_part)
        .map_err(|e| format!("创建临时下载文件失败: {e}"))?;
    file.set_len(total_bytes)
        .map_err(|e| format!("预分配磁盘空间失败: {e}"))?;
    drop(file);

    let chunk_size = total_bytes.div_ceil(PARALLEL_WORKERS as u64);
    let downloaded = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let mut handles = Vec::with_capacity(PARALLEL_WORKERS);

    for worker_idx in 0..PARALLEL_WORKERS {
        let start = worker_idx as u64 * chunk_size;
        if start >= total_bytes {
            break;
        }
        let end = ((worker_idx as u64 + 1) * chunk_size - 1).min(total_bytes - 1);
        let client = client.clone();
        let url = direct_url.to_owned();
        let part_path = dest_part.to_path_buf();
        let downloaded = Arc::clone(&downloaded);
        let label = source_label.to_owned();
        let cb = Arc::clone(&on_progress);

        handles.push(tokio::spawn(async move {
            let mut offset = start;
            let mut attempts = 0u8;
            while offset <= end {
                attempts += 1;
                let range_header = format!("bytes={offset}-{end}");
                let resp = match client
                    .get(&url)
                    .header(RANGE, range_header)
                    .timeout(CHUNK_TIMEOUT)
                    .send()
                    .await
                {
                    Ok(r) if r.status().as_u16() == 206 => r,
                    Ok(r) => {
                        if attempts >= 3 {
                            return Err(format!("分片下载返回 HTTP {}", r.status().as_u16()));
                        }
                        tokio::time::sleep(Duration::from_millis(400 * attempts as u64)).await;
                        continue;
                    }
                    Err(e) => {
                        if attempts >= 3 {
                            return Err(format!("分片下载连接中断: {e}"));
                        }
                        tokio::time::sleep(Duration::from_millis(400 * attempts as u64)).await;
                        continue;
                    }
                };

                let mut resp = resp;
                let mut f = OpenOptions::new()
                    .write(true)
                    .open(&part_path)
                    .map_err(|e| format!("打开分片写入句柄失败: {e}"))?;
                f.seek(SeekFrom::Start(offset))
                    .map_err(|e| format!("定位分片写入位置失败: {e}"))?;

                let mut chunk_err = None;
                while let Some(chunk_res) = resp.chunk().await.transpose() {
                    match chunk_res {
                        Ok(bytes) => {
                            let remaining = (end - offset + 1) as usize;
                            let take = bytes.len().min(remaining);
                            f.write_all(&bytes[..take])
                                .map_err(|e| format!("写入分片数据失败: {e}"))?;
                            offset += take as u64;
                            let total_done =
                                downloaded.fetch_add(take as u64, Ordering::Relaxed) + take as u64;
                            let secs = started.elapsed().as_secs_f64().max(0.05);
                            cb(DownloadProgress {
                                downloaded_bytes: total_done,
                                total_bytes,
                                speed_bps: (total_done as f64 / secs) as u64,
                                source_label: label.clone(),
                                phase: "downloading",
                            });
                            if offset > end {
                                break;
                            }
                        }
                        Err(e) => {
                            chunk_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = chunk_err {
                    if attempts >= 3 {
                        return Err(format!("分片读取流异常: {e}"));
                    }
                    tokio::time::sleep(Duration::from_millis(400 * attempts as u64)).await;
                }
            }
            Ok::<(), String>(())
        }));
    }

    for h in handles {
        h.await
            .map_err(|e| format!("并发下载任务异常退出: {e}"))??;
    }
    Ok(())
}

async fn download_single_stream_resumable(
    client: &Client,
    url: &str,
    expected_total: u64,
    dest_part: &Path,
    source_label: &str,
    on_progress: Arc<dyn Fn(DownloadProgress) + Send + Sync>,
) -> Result<(), String> {
    let existing_len = fs::metadata(dest_part).map(|m| m.len()).unwrap_or(0);
    let mut req = client.get(url).timeout(CHUNK_TIMEOUT);
    let mut resume_from = 0u64;
    if existing_len > 0 && (expected_total == 0 || existing_len < expected_total) {
        req = req.header(RANGE, format!("bytes={existing_len}-"));
        resume_from = existing_len;
    }

    let mut res = req
        .send()
        .await
        .map_err(|e| format!("发起下载请求失败: {e}"))?;

    let status = res.status().as_u16();
    if status == 416 {
        let _ = fs::remove_file(dest_part);
        resume_from = 0;
        res = client
            .get(url)
            .timeout(CHUNK_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("重新发起下载请求失败: {e}"))?;
    } else if !res.status().is_success() {
        return Err(format!("下载响应异常: HTTP {status}"));
    }

    let resumed = res.status().as_u16() == 206 && resume_from > 0;
    let total_bytes = res
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|len| if resumed { len + resume_from } else { len })
        .unwrap_or(expected_total);

    let mut file = if resumed {
        OpenOptions::new()
            .append(true)
            .open(dest_part)
            .map_err(|e| format!("打开断点续传文件失败: {e}"))?
    } else {
        resume_from = 0;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dest_part)
            .map_err(|e| format!("创建临时下载文件失败: {e}"))?
    };

    let mut written = resume_from;
    let started = Instant::now();
    let mut last_report = Instant::now();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|e| format!("读取下载流失败: {e}"))?
    {
        file.write_all(&chunk)
            .map_err(|e| format!("写入临时文件失败: {e}"))?;
        written += chunk.len() as u64;
        if last_report.elapsed() >= Duration::from_millis(120) || written == total_bytes {
            let secs = started.elapsed().as_secs_f64().max(0.05);
            let delta = written.saturating_sub(resume_from);
            on_progress(DownloadProgress {
                downloaded_bytes: written,
                total_bytes,
                speed_bps: (delta as f64 / secs) as u64,
                source_label: source_label.to_owned(),
                phase: "downloading",
            });
            last_report = Instant::now();
        }
    }
    file.flush()
        .map_err(|e| format!("刷新临时下载文件失败: {e}"))?;
    Ok(())
}

fn decompress_gzip_and_hash(src_gz: &Path, dest_raw: &Path) -> io::Result<String> {
    let input = File::open(src_gz)?;
    let mut decoder = GzDecoder::new(input);
    let mut out = File::create(dest_raw)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = decoder.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
    }
    out.flush()?;
    Ok(format!("{:x}", hasher.finalize()))
}

#[allow(unused_variables)]
fn verify_and_finalize(
    downloaded_part: &Path,
    final_dest: &Path,
    compression: &str,
    expected_wire_sha256: &str,
    expected_final_sha256: &str,
    make_executable: bool,
) -> Result<(), String> {
    if !expected_wire_sha256.is_empty() {
        let actual_wire = sha256_file(downloaded_part)
            .map_err(|e| format!("计算下载文件 SHA-256 失败: {e}"))?;
        if !actual_wire.eq_ignore_ascii_case(expected_wire_sha256) {
            return Err(format!(
                "下载文件完整性校验失败（期望 {}，实际 {}）",
                expected_wire_sha256, actual_wire
            ));
        }
    }

    let staged_final = final_dest.with_extension("staging");
    if compression == "gzip" {
        let actual_raw = decompress_gzip_and_hash(downloaded_part, &staged_final)
            .map_err(|e| format!("流式解压 gzip 组件失败: {e}"))?;
        if !actual_raw.eq_ignore_ascii_case(expected_final_sha256) {
            let _ = fs::remove_file(&staged_final);
            return Err(format!(
                "解压后组件 SHA-256 不匹配（期望 {}，实际 {}）",
                expected_final_sha256, actual_raw
            ));
        }
    } else {
        let actual_raw = sha256_file(downloaded_part)
            .map_err(|e| format!("核验下载组件 SHA-256 失败: {e}"))?;
        if !actual_raw.eq_ignore_ascii_case(expected_final_sha256) {
            return Err(format!(
                "组件 SHA-256 不匹配（期望 {}，实际 {}）",
                expected_final_sha256, actual_raw
            ));
        }
        fs::rename(downloaded_part, &staged_final)
            .or_else(|_| fs::copy(downloaded_part, &staged_final).map(|_| ()))
            .map_err(|e| format!("暂存组件文件失败: {e}"))?;
    }

    #[cfg(unix)]
    if make_executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staged_final, fs::Permissions::from_mode(0o755));
    }

    if let Some(parent) = final_dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建组件缓存目录失败: {e}"))?;
    }
    fs::rename(&staged_final, final_dest)
        .or_else(|_| {
            fs::copy(&staged_final, final_dest)?;
            fs::remove_file(&staged_final)
        })
        .map_err(|e| format!("落盘组件缓存失败: {e}"))?;
    let _ = fs::remove_file(downloaded_part);
    Ok(())
}

fn is_cached_file_valid(path: &Path, expected_sha256: &str) -> bool {
    if !path.is_file() {
        return false;
    }
    if let Ok(actual) = sha256_file(path) {
        if actual.eq_ignore_ascii_case(expected_sha256) {
            return true;
        }
    }
    let _ = fs::remove_file(path);
    false
}

async fn download_via_client(
    active_client: &Client,
    source: &ResolvedSource,
    part_path: &Path,
    on_progress: Arc<dyn Fn(DownloadProgress) + Send + Sync>,
) -> Result<(), String> {
    match probe_range_support(active_client, &source.url).await {
        Ok((direct_url, Some(len), true)) if len >= PARALLEL_THRESHOLD_BYTES => {
            download_parallel_ranges(
                active_client,
                &direct_url,
                len,
                part_path,
                &source.label,
                on_progress,
            )
            .await
        }
        Ok((direct_url, len_opt, _)) => {
            download_single_stream_resumable(
                active_client,
                &direct_url,
                len_opt.unwrap_or(source.expected_wire_size),
                part_path,
                &source.label,
                on_progress,
            )
            .await
        }
        Err(_) => {
            download_single_stream_resumable(
                active_client,
                &source.url,
                source.expected_wire_size,
                part_path,
                &source.label,
                on_progress,
            )
            .await
        }
    }
}

async fn download_single_spec(
    client: &Client,
    direct_client: &Client,
    remote: Option<&RemoteTargetComponents>,
    spec: &FileDownloadSpec,
    entry_dir: &Path,
    on_progress: Arc<dyn Fn(DownloadProgress) + Send + Sync>,
) -> Result<PathBuf, String> {
    let cached_path = entry_dir.join(&spec.filename);
    if is_cached_file_valid(&cached_path, &spec.expected_sha256) {
        return Ok(cached_path);
    }

    let sources = resolve_sources_for_spec(remote, spec);
    if sources.is_empty() {
        return Err(format!(
            "未能找到 {} 的可用下载源（请检查网络连接或稍后重试）",
            spec.display_name
        ));
    }

    let proxy_set = has_proxy_env();
    let mut errors = Vec::new();
    for source in sources {
        let part_path = entry_dir.join(format!("{}.part", spec.filename));
        let domestic = is_domestic_mirror_url(&source.url);
        // 国内 COS / 官网镜像在本机存在代理变量时优先直连，避免劣质或失效代理拖慢/阻断国内高速下载
        let primary_client = if domestic && proxy_set {
            direct_client
        } else {
            client
        };
        let fallback_client = if domestic && proxy_set {
            Some(client)
        } else if domestic {
            Some(direct_client)
        } else {
            None
        };

        let mut download_res =
            download_via_client(primary_client, &source, &part_path, Arc::clone(&on_progress))
                .await;
        if download_res.is_err() {
            if let Some(alt_client) = fallback_client {
                download_res = download_via_client(
                    alt_client,
                    &source,
                    &part_path,
                    Arc::clone(&on_progress),
                )
                .await;
            }
        }

        if let Err(err) = download_res {
            errors.push(format!("[{}] {err}", source.label));
            continue;
        }

        on_progress(DownloadProgress {
            downloaded_bytes: source.expected_wire_size,
            total_bytes: source.expected_wire_size,
            speed_bps: 0,
            source_label: source.label.clone(),
            phase: if source.compression == "gzip" {
                "decompressing"
            } else {
                "verifying"
            },
        });

        match verify_and_finalize(
            &part_path,
            &cached_path,
            &source.compression,
            &source.expected_wire_sha256,
            &spec.expected_sha256,
            spec.make_executable,
        ) {
            Ok(()) => return Ok(cached_path),
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                errors.push(format!("[{}] {err}", source.label));
            }
        }
    }

    Err(format!(
        "{} 下载失败（已依次尝试 {} 个加速源）: {}",
        spec.display_name,
        errors.len(),
        errors.join("；")
    ))
}

/// 确保组件制品及其伴随运行库均就绪于本地持久化 SHA-256 缓存目录：
/// 主文件与所有伴随文件全部命中缓存则立即返回（0 字节网络流量）；否则按多源回退链并发下载并双重验签。
pub async fn ensure_component(
    manifest: &BundleManifest,
    id: ComponentId,
    artifact: &BundledArtifact,
    cache_root_override: Option<&Path>,
    on_progress: Arc<dyn Fn(DownloadProgress) + Send + Sync>,
) -> Result<PathBuf, String> {
    let cache_root = match cache_root_override {
        Some(p) => p.to_path_buf(),
        None => default_cache_dir()?,
    };
    let filename = artifact.effective_filename();
    let entry_dir = cache_root.join(artifact.sha256.to_ascii_lowercase());
    let main_cached_path = entry_dir.join(&filename);
    let is_codex_package = artifact.format.eq_ignore_ascii_case("codex_package");
    let make_executable =
        (id.is_cli() && !is_codex_package) || artifact.format.eq_ignore_ascii_case("appimage");

    let mut specs = Vec::with_capacity(1 + artifact.companions.len());
    specs.push(FileDownloadSpec {
        remote_key: id.as_str().to_owned(),
        display_name: id.title().to_owned(),
        filename,
        expected_sha256: artifact.sha256.clone(),
        expected_size: artifact.size,
        compressed_sha256: artifact.compressed_sha256.clone(),
        compressed_size: artifact.compressed_size,
        upstream_url: artifact.upstream_url.clone(),
        make_executable,
        allow_archive_upstream: is_codex_package,
    });
    for comp in &artifact.companions {
        specs.push(FileDownloadSpec {
            remote_key: comp.id.clone(),
            display_name: format!("{} ({})", id.title(), comp.filename),
            filename: comp.filename.clone(),
            expected_sha256: comp.sha256.clone(),
            expected_size: comp.size,
            compressed_sha256: comp.compressed_sha256.clone(),
            compressed_size: comp.compressed_size,
            upstream_url: String::new(),
            make_executable: true,
            allow_archive_upstream: false,
        });
    }

    // 1. 优先命中本地校验缓存：主文件与全部伴随文件均完整匹配才直接 0 流量返回
    let missing_specs: Vec<&FileDownloadSpec> = specs
        .iter()
        .filter(|spec| !is_cached_file_valid(&entry_dir.join(&spec.filename), &spec.expected_sha256))
        .collect();
    if missing_specs.is_empty() {
        return Ok(main_cached_path);
    }

    fs::create_dir_all(&entry_dir).map_err(|e| format!("创建本地组件缓存目录失败: {e}"))?;
    let client = build_client()?;
    let direct_client = build_direct_client()?;
    let remote = fetch_remote_components(&client, &direct_client, manifest).await;

    let aggregate_total: u64 = missing_specs.iter().map(|s| s.wire_size_hint()).sum();
    let mut completed_prefix = 0u64;

    for spec in missing_specs {
        let spec_hint = spec.wire_size_hint();
        let prefix = completed_prefix;
        let parent_cb = Arc::clone(&on_progress);
        let mapped_cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |prog| {
            let total = aggregate_total.max(prefix.saturating_add(prog.total_bytes));
            let done = prefix.saturating_add(prog.downloaded_bytes).min(total.max(1));
            parent_cb(DownloadProgress {
                downloaded_bytes: done,
                total_bytes: total,
                speed_bps: prog.speed_bps,
                source_label: prog.source_label,
                phase: prog.phase,
            });
        });

        download_single_spec(
            &client,
            &direct_client,
            remote.as_ref(),
            spec,
            &entry_dir,
            mapped_cb,
        )
        .await?;
        completed_prefix = completed_prefix.saturating_add(spec_hint);
    }

    Ok(main_cached_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{BundleMode, BundledCompanion};
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sha256_bytes(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        format!("{:x}", h.finalize())
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[tokio::test]
    async fn downloads_gzipped_component_with_fallback_and_hits_local_cache() {
        let raw_payload = b"hello-thin-installer-verified-binary-payload-1234567890".repeat(256);
        let raw_sha = sha256_bytes(&raw_payload);
        let gz_payload = gzip_bytes(&raw_payload);
        let gz_sha = sha256_bytes(&gz_payload);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let gz_clone = gz_payload.clone();
        let raw_sha_c = raw_sha.clone();
        let gz_sha_c = gz_sha.clone();
        let base_clone = base_url.clone();
        let hit_counter = Arc::new(AtomicU64::new(0));
        let hits = Arc::clone(&hit_counter);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let gz_data = gz_clone.clone();
                let r_sha = raw_sha_c.clone();
                let g_sha = gz_sha_c.clone();
                let base = base_clone.clone();
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let parts: Vec<&str> = first.split_whitespace().collect();
                    let method = parts.first().copied().unwrap_or("GET");
                    let path = parts.get(1).copied().unwrap_or("/");

                    if path == "/api/downloads/components/windows-x64" {
                        let body = serde_json::json!({
                            "target": "windows-x64",
                            "releaseVersion": "0.2.0",
                            "generatedAt": "2026-12-12T10:00:00Z",
                            "components": {
                                "claude": {
                                    "sha256": r_sha,
                                    "compression": "gzip",
                                    "compressedSha256": g_sha,
                                    "compressedSize": gz_data.len(),
                                    "urls": [
                                        format!("{base}/broken-primary"),
                                        format!("{base}/api/downloads/component/windows-x64/claude")
                                    ]
                                }
                            }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if path == "/broken-primary" {
                        let _ = sock
                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if path == "/api/downloads/component/windows-x64/claude" {
                        hits.fetch_add(1, Ordering::Relaxed);
                        if method == "HEAD" {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                gz_data.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                gz_data.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&gz_data).await;
                        }
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let artifact = BundledArtifact {
            id: "claude".into(),
            title: "Claude Code".into(),
            kind: "cli".into(),
            version: "2.1.334".into(),
            minimum_version: "2.1.334".into(),
            format: "binary".into(),
            relative_path: String::new(),
            filename: "claude.exe".into(),
            sha256: raw_sha.clone(),
            size: raw_payload.len() as u64,
            compression: "gzip".into(),
            compressed_sha256: gz_sha,
            compressed_size: gz_payload.len() as u64,
            upstream_url: String::new(),
            companions: Vec::new(),
        };
        let mut components = BTreeMap::new();
        components.insert(ComponentId::Claude, artifact.clone());
        let manifest = BundleManifest {
            schema_version: 2,
            target: "windows-x64".into(),
            mode: BundleMode::Thin,
            stub: false,
            download_base_url: Some(base_url),
            components,
        };

        let path1 = ensure_component(
            &manifest,
            ComponentId::Claude,
            &artifact,
            Some(tmp.path()),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path1).unwrap(), raw_payload);
        let hits_after_first = hit_counter.load(Ordering::Relaxed);
        assert!(hits_after_first >= 1);

        let path2 = ensure_component(
            &manifest,
            ComponentId::Claude,
            &artifact,
            Some(tmp.path()),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(path1, path2);
        assert_eq!(hit_counter.load(Ordering::Relaxed), hits_after_first);

        server.abort();
    }

    #[tokio::test]
    async fn downloads_codex_with_code_mode_host_companion_and_repairs_missing_companion() {
        let codex_raw = b"codex-main-binary-v0.177.3".repeat(64);
        let codex_sha = sha256_bytes(&codex_raw);
        let codex_gz = gzip_bytes(&codex_raw);
        let codex_gz_sha = sha256_bytes(&codex_gz);

        let host_raw = b"codex-code-mode-host-binary-v0.177.3".repeat(64);
        let host_sha = sha256_bytes(&host_raw);
        let host_gz = gzip_bytes(&host_raw);
        let host_gz_sha = sha256_bytes(&host_gz);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let base_clone = base_url.clone();
        let codex_gz_c = codex_gz.clone();
        let host_gz_c = host_gz.clone();
        let codex_sha_c = codex_sha.clone();
        let codex_gz_sha_c = codex_gz_sha.clone();
        let host_sha_c = host_sha.clone();
        let host_gz_sha_c = host_gz_sha.clone();
        let main_hits = Arc::new(AtomicU64::new(0));
        let host_hits = Arc::new(AtomicU64::new(0));
        let main_hits_c = Arc::clone(&main_hits);
        let host_hits_c = Arc::clone(&host_hits);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_clone.clone();
                let c_gz = codex_gz_c.clone();
                let h_gz = host_gz_c.clone();
                let c_sha = codex_sha_c.clone();
                let c_gsha = codex_gz_sha_c.clone();
                let h_sha = host_sha_c.clone();
                let h_gsha = host_gz_sha_c.clone();
                let m_hits = Arc::clone(&main_hits_c);
                let h_hits = Arc::clone(&host_hits_c);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let parts: Vec<&str> = first.split_whitespace().collect();
                    let method = parts.first().copied().unwrap_or("GET");
                    let path = parts.get(1).copied().unwrap_or("/");

                    if path == "/api/downloads/components/windows-x64" {
                        let body = serde_json::json!({
                            "target": "windows-x64",
                            "components": {
                                "codex": {
                                    "sha256": c_sha,
                                    "compression": "gzip",
                                    "compressedSha256": c_gsha,
                                    "compressedSize": c_gz.len(),
                                    "urls": [format!("{base}/api/downloads/component/windows-x64/codex")]
                                },
                                "codex-code-mode-host": {
                                    "sha256": h_sha,
                                    "compression": "gzip",
                                    "compressedSha256": h_gsha,
                                    "compressedSize": h_gz.len(),
                                    "urls": [format!("{base}/api/downloads/component/windows-x64/codex-code-mode-host")]
                                }
                            }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if path == "/api/downloads/component/windows-x64/codex" {
                        if method != "HEAD" {
                            m_hits.fetch_add(1, Ordering::Relaxed);
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            c_gz.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = sock.write_all(&c_gz).await;
                        }
                    } else if path == "/api/downloads/component/windows-x64/codex-code-mode-host" {
                        if method != "HEAD" {
                            h_hits.fetch_add(1, Ordering::Relaxed);
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            h_gz.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = sock.write_all(&h_gz).await;
                        }
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let artifact = BundledArtifact {
            id: "codex".into(),
            title: "Codex CLI".into(),
            kind: "cli".into(),
            version: "0.177.3".into(),
            minimum_version: "0.177.3".into(),
            format: "binary".into(),
            relative_path: String::new(),
            filename: "codex.exe".into(),
            sha256: codex_sha.clone(),
            size: codex_raw.len() as u64,
            compression: "gzip".into(),
            compressed_sha256: codex_gz_sha,
            compressed_size: codex_gz.len() as u64,
            upstream_url: String::new(),
            companions: vec![BundledCompanion {
                id: "codex-code-mode-host".into(),
                filename: "codex-code-mode-host.exe".into(),
                relative_path: String::new(),
                sha256: host_sha.clone(),
                size: host_raw.len() as u64,
                compression: "gzip".into(),
                compressed_sha256: host_gz_sha,
                compressed_size: host_gz.len() as u64,
            }],
        };
        let mut components = BTreeMap::new();
        components.insert(ComponentId::Codex, artifact.clone());
        let manifest = BundleManifest {
            schema_version: 2,
            target: "windows-x64".into(),
            mode: BundleMode::Thin,
            stub: false,
            download_base_url: Some(base_url),
            components,
        };

        // 模拟老缓存里已有 codex.exe 但缺 codex-code-mode-host.exe：只补下伴随文件，不重下主文件
        let entry_dir = tmp.path().join(&codex_sha);
        fs::create_dir_all(&entry_dir).unwrap();
        fs::write(entry_dir.join("codex.exe"), &codex_raw).unwrap();

        let main_path = ensure_component(
            &manifest,
            ComponentId::Codex,
            &artifact,
            Some(tmp.path()),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&main_path).unwrap(), codex_raw);
        assert_eq!(
            fs::read(main_path.parent().unwrap().join("codex-code-mode-host.exe")).unwrap(),
            host_raw
        );
        assert_eq!(main_hits.load(Ordering::Relaxed), 0);
        assert_eq!(host_hits.load(Ordering::Relaxed), 1);

        server.abort();
    }

    #[test]
    fn upgrades_orca_artifact_only_when_remote_version_is_strictly_newer_and_verified() {
        let base = BundledArtifact {
            id: "orca".into(),
            title: "Orca".into(),
            kind: "desktop".into(),
            version: "1.4.299".into(),
            minimum_version: "1.4.298".into(),
            format: "nsis".into(),
            relative_path: "payload/orca/orca-windows-setup.exe".into(),
            filename: "orca-windows-setup.exe".into(),
            sha256: "a".repeat(64),
            size: 100,
            compression: "none".into(),
            compressed_sha256: "a".repeat(64),
            compressed_size: 100,
            upstream_url: "https://github.com/stablyai/orca/releases/download/v1.4.299/orca.exe".into(),
            companions: Vec::new(),
        };

        // 远端版本更新 -> 采信新版、清空 relative_path 与海外 upstream_url，升级 minimum_version 到新版
        let newer = RemoteComponentEntry {
            version: "1.5.10".into(),
            filename: "orca-windows-setup.exe".into(),
            sha256: "b".repeat(64),
            size: 200,
            compression: "none".into(),
            compressed_sha256: "b".repeat(64),
            compressed_size: 200,
            urls: vec!["https://www.token-matrix.com/api/downloads/component/windows-x64/orca".into()],
        };
        let upgraded = select_newer_remote_artifact(&base, &newer).unwrap();
        assert_eq!(upgraded.version, "1.5.10");
        assert_eq!(upgraded.minimum_version, "1.5.10");
        assert_eq!(upgraded.sha256, "b".repeat(64));
        assert!(upgraded.relative_path.is_empty());
        assert!(upgraded.upstream_url.is_empty());

        // 同版本或更旧版本 -> 不覆盖内置稳定元数据
        let same = RemoteComponentEntry {
            version: "1.4.299".into(),
            ..newer
        };
        assert!(select_newer_remote_artifact(&base, &same).is_none());
    }

    #[tokio::test]
    async fn resolves_and_downloads_newer_orca_from_domestic_mirror() {
        let new_orca_bytes = b"orca-v1.5.10-domestic-verified-installer".repeat(32);
        let new_orca_sha = sha256_bytes(&new_orca_bytes);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let base_c = base_url.clone();
        let data_c = new_orca_bytes.clone();
        let sha_c = new_orca_sha.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_c.clone();
                let data = data_c.clone();
                let sha = sha_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let parts: Vec<&str> = first.split_whitespace().collect();
                    let method = parts.first().copied().unwrap_or("GET");
                    let path = parts.get(1).copied().unwrap_or("/");

                    if path == "/api/downloads/components/windows-x64" {
                        let body = serde_json::json!({
                            "target": "windows-x64",
                            "components": {
                                "orca": {
                                    "version": "1.5.10",
                                    "filename": "orca-windows-setup.exe",
                                    "sha256": sha,
                                    "size": data.len(),
                                    "compression": "none",
                                    "compressedSha256": sha,
                                    "compressedSize": data.len(),
                                    "urls": [format!("{base}/api/downloads/component/windows-x64/orca")]
                                }
                            }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if path == "/api/downloads/component/windows-x64/orca" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = sock.write_all(&data).await;
                        }
                    }
                });
            }
        });

        let bundled_orca = BundledArtifact {
            id: "orca".into(),
            title: "Orca".into(),
            kind: "desktop".into(),
            version: "1.4.299".into(),
            minimum_version: "1.4.298".into(),
            format: "nsis".into(),
            relative_path: String::new(),
            filename: "orca-windows-setup.exe".into(),
            sha256: "1".repeat(64),
            size: 10,
            compression: "none".into(),
            compressed_sha256: "1".repeat(64),
            compressed_size: 10,
            upstream_url: String::new(),
            companions: Vec::new(),
        };
        let mut components = BTreeMap::new();
        components.insert(ComponentId::Orca, bundled_orca.clone());
        let manifest = BundleManifest {
            schema_version: 2,
            target: "windows-x64".into(),
            mode: BundleMode::Thin,
            stub: false,
            download_base_url: Some(base_url),
            components,
        };

        let resolved = resolve_latest_remote_artifact(&manifest, ComponentId::Orca, &bundled_orca)
            .await
            .expect("should resolve newer remote Orca");
        assert_eq!(resolved.version, "1.5.10");
        assert_eq!(resolved.sha256, new_orca_sha);

        let tmp = tempfile::tempdir().unwrap();
        let downloaded = ensure_component(
            &manifest,
            ComponentId::Orca,
            &resolved,
            Some(tmp.path()),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&downloaded).unwrap(), new_orca_bytes);

        server.abort();
    }
}
