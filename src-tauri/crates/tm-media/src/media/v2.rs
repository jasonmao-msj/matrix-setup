//! `tm-media v0.7.0` 通用多模态网关 `/v2/media/*` 执行器。
//!
//! 核心职责：
//! - 严格 4 工具执行（`media_catalog` / `media_generate` / `media_status` / `media_cancel`）与隐藏 `media` 热升级别名转译；
//! - 确定性 `Idempotency-Key` 防重复扣费；
//! - 自定义 `redirect::Policy` + 显式跳转处理器实现安全零泄漏 302 边缘下载（跨 Host 强制剥离鉴权与 `X-TM-*` 头）；
//! - 默认落盘 `~/TokenMatrix/media/YYYY-MM-DD/HHmm-{model}-{short_ref}.{ext}`，支持 Orca 原生内嵌播放、ASR >2KB 截断防爆上下文、Music 元数据与 3D 预览图优先下载；
//! - 慢视频抗超时：支持 `_meta.progressToken` 5s 进度保活（最长 240s）与无进度宿主单次 `Prefer: wait=40` `auto_continue` 静默续等 + 省略 `job_id` 自动找回；
//! - 透传 7 类有温度可自救报错（`billing_note`/`user_message`/`suggested_action`/`fallback_models`/`#short_ref`）与 v1.5 确认规则（图片零确认直出，无 ¥50/7天门槛文案）。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use reqwest::Url;
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::v2_assets::{
    AssetFailureInfo, PreparedLocalAsset, clean_and_resolve_local_path, lookup_cached_asset_id,
    prepare_local_asset_with_host, presign_request_body, remember_cached_asset_id,
    stream_put_to_presigned_url_with_context, v2_cache_dir,
};
use super::{
    attach_mcp_headers, detect_media_format, encode_path_segment, now_epoch_millis, opt_bool,
    opt_object, opt_string, opt_string_array, opt_u64, path_to_file_url, sanitize_upstream_detail,
    write_atomic,
};
use crate::blackbox::{self, AssetMeta, BlackboxEvent, extract_safe_host};
use crate::credentials::{
    Host, ResolvedCredentials, current_home_dir, is_loopback_host, is_loopback_url,
    media_credentials, redact_optional_secret,
};

const DEFAULT_ALLOWED_DOWNLOAD_HOST: &str = "media.token-matrix.com";
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB
const MAX_JSON_RESP_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB
const DEFAULT_NO_PROGRESS_WAIT_SECS: u64 = 40;
const DEFAULT_PROGRESS_WAIT_SECS: u64 = 15;
const DEFAULT_PROGRESS_INTERVAL_MS: u64 = 5_000;
const DEFAULT_PROGRESS_MAX_WAIT_SECS: u64 = 240;
const ASR_INLINE_MAX_BYTES: usize = 2048;
const ASR_PREVIEW_MAX_CHARS: usize = 800;
const PENDING_QUOTE_TTL: Duration = Duration::from_secs(300);

/// 注入到每一条工具报错中的强制 Agent 行为指令，彻底杜绝主模型越权抓网页、查本地 Key 或自行编造原因。
pub const AGENT_ERROR_DIRECTIVE: &str = "【强制要求】请立即停止重试或绕路（严禁尝试打开网页端、执行 curl/脚本或检查/要求用户配置本地或第三方 API Key）。请直接将上述 error.user_message（真实原因）、error.billing_note（扣费说明）、error.suggested_action（建议下一步）及 fallback_models（如有）如实转告用户，并附上查询短码 short_ref（如有）；信息不足时如实说明，绝不允许自行猜测或编造原因。";

/// MCP 进度回调载荷（对应 `notifications/progress`）。
pub struct ProgressUpdate<'a> {
    pub progress: u64,
    pub total: Option<u64>,
    pub message: &'a str,
}

pub type ProgressCallback<'a> = &'a mut dyn FnMut(ProgressUpdate<'_>);

pub(super) struct V2Session {
    session_id: String,
    pending_quotes: RefCell<VecDeque<PendingV2Quote>>,
    idempotency_gen: RefCell<HashMap<[u8; 32], u64>>,
    downloaded_jobs: RefCell<HashSet<String>>,
}

struct PendingV2Quote {
    quote_id: String,
    owner: [u8; 32],
    payload: Value,
    output_dir: Option<String>,
    quoted_cny: Option<String>,
    expires: Instant,
}

impl Default for V2Session {
    fn default() -> Self {
        let session_id = format!("s{}-{}", std::process::id(), now_epoch_millis());
        Self {
            session_id,
            pending_quotes: RefCell::new(VecDeque::new()),
            idempotency_gen: RefCell::new(HashMap::new()),
            downloaded_jobs: RefCell::new(HashSet::new()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DownloadedJobsDisk {
    jobs: Vec<String>,
}

impl V2Session {
    fn remember_quote(&self, quote: PendingV2Quote) {
        let mut q = self.pending_quotes.borrow_mut();
        q.retain(|item| item.expires > Instant::now() && item.quote_id != quote.quote_id);
        while q.len() >= 16 {
            q.pop_front();
        }
        q.push_back(quote);
    }

    fn find_quote(&self, quote_id: &str, owner: [u8; 32]) -> Option<(Value, Option<String>, Option<String>)> {
        let mut q = self.pending_quotes.borrow_mut();
        q.retain(|item| item.expires > Instant::now());
        q.iter()
            .find(|item| item.quote_id == quote_id && item.owner == owner)
            .map(|item| (item.payload.clone(), item.output_dir.clone(), item.quoted_cny.clone()))
    }

    fn forget_quote(&self, quote_id: &str) {
        self.pending_quotes
            .borrow_mut()
            .retain(|item| item.quote_id != quote_id);
    }

    fn next_idempotency_key(
        &self,
        owner: [u8; 32],
        canonical_body: &[u8],
        quote_id: Option<&str>,
        explicit_key: Option<&str>,
    ) -> (String, [u8; 32]) {
        let body_hash: [u8; 32] = Sha256::new()
            .chain_update(owner)
            .chain_update([0])
            .chain_update(canonical_body)
            .finalize()
            .into();

        if let Some(raw) = explicit_key.filter(|k| is_valid_idempotency_key(k)) {
            return (raw.to_string(), body_hash);
        }

        if let Some(qid) = quote_id.map(str::trim).filter(|s| !s.is_empty()) {
            let digest = Sha256::new()
                .chain_update(qid.as_bytes())
                .chain_update([0])
                .chain_update(canonical_body)
                .finalize();
            return (format!("tm-q-{}", hex_prefix(&digest, 16)), body_hash);
        }

        let generation = *self.idempotency_gen.borrow().get(&body_hash).unwrap_or(&0);
        let digest = Sha256::new()
            .chain_update(self.session_id.as_bytes())
            .chain_update([0])
            .chain_update(body_hash)
            .chain_update(generation.to_le_bytes())
            .finalize();
        (format!("tm-g-{}", hex_prefix(&digest, 16)), body_hash)
    }

    fn advance_idempotency_gen(&self, body_hash: [u8; 32]) {
        let mut map = self.idempotency_gen.borrow_mut();
        let entry = map.entry(body_hash).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    fn is_job_downloaded(&self, job_id: &str) -> bool {
        if self.downloaded_jobs.borrow().contains(job_id) {
            return true;
        }
        let disk = load_downloaded_jobs();
        disk.jobs.iter().any(|id| id == job_id)
    }

    fn mark_job_downloaded(&self, job_id: &str) {
        self.downloaded_jobs
            .borrow_mut()
            .insert(job_id.to_string());
        let mut disk = load_downloaded_jobs();
        if !disk.jobs.iter().any(|id| id == job_id) {
            disk.jobs.push(job_id.to_string());
            if disk.jobs.len() > 256 {
                let excess = disk.jobs.len() - 256;
                disk.jobs.drain(0..excess);
            }
            save_downloaded_jobs(&disk);
        }
    }
}

fn downloaded_jobs_path() -> PathBuf {
    v2_cache_dir().join("downloaded-jobs-v2.json")
}

fn load_downloaded_jobs() -> DownloadedJobsDisk {
    let Ok(raw) = fs::read_to_string(downloaded_jobs_path()) else {
        return DownloadedJobsDisk::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_downloaded_jobs(store: &DownloadedJobsDisk) {
    let path = downloaded_jobs_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(store) {
        let _ = write_atomic(&path, &bytes);
    }
}

fn hex_prefix(bytes: &[u8], byte_len: usize) -> String {
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes.iter().take(byte_len) {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_valid_idempotency_key(s: &str) -> bool {
    let len = s.len();
    (8..=128).contains(&len)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn no_progress_wait_secs() -> u64 {
    std::env::var("TM_MEDIA_NO_PROGRESS_WAIT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(1, DEFAULT_NO_PROGRESS_WAIT_SECS))
        .unwrap_or(DEFAULT_NO_PROGRESS_WAIT_SECS)
}

fn progress_wait_secs() -> u64 {
    std::env::var("TM_MEDIA_PROGRESS_WAIT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(1, 30))
        .unwrap_or(DEFAULT_PROGRESS_WAIT_SECS)
}

fn progress_interval() -> Duration {
    let ms = std::env::var("TM_MEDIA_PROGRESS_INTERVAL_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(10, 30_000))
        .unwrap_or(DEFAULT_PROGRESS_INTERVAL_MS);
    Duration::from_millis(ms)
}

fn progress_max_wait() -> Duration {
    let secs = std::env::var("TM_MEDIA_MAX_WAIT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(1, 600))
        .unwrap_or(DEFAULT_PROGRESS_MAX_WAIT_SECS);
    Duration::from_secs(secs)
}

fn gateway_retry_base_ms() -> u64 {
    std::env::var("TM_MEDIA_GATEWAY_RETRY_BASE_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1_000)
}

fn parse_short_retry_after_ms(resp: &Response) -> Option<u64> {
    let secs = header_str(resp, "Retry-After")?.parse::<u64>().ok()?;
    (1..=5).contains(&secs).then_some(secs * 1_000)
}

struct ReadGatewayResponse {
    status: u16,
    short_ref: Option<String>,
    trace_id: Option<String>,
    cf_ray: Option<String>,
    retry_after: Option<String>,
    bytes: Vec<u8>,
}

struct V2ToolTrace {
    started: Instant,
    model: Option<String>,
    modality: Option<String>,
    op: Option<String>,
    stage: Option<String>,
    http_status: Option<u16>,
    error_class: Option<String>,
    error_code: Option<String>,
    short_ref: Option<String>,
    job_id: Option<String>,
    trace_id: Option<String>,
    cf_ray: Option<String>,
    auto_continue: u32,
    asset_meta: Option<AssetMeta>,
    download_host: Option<String>,
}

impl V2ToolTrace {
    fn new(op: Option<&str>) -> Self {
        Self {
            started: Instant::now(),
            model: None,
            modality: None,
            op: op.map(ToString::to_string),
            stage: None,
            http_status: None,
            error_class: None,
            error_code: None,
            short_ref: None,
            job_id: None,
            trace_id: None,
            cf_ray: None,
            auto_continue: 0,
            asset_meta: None,
            download_host: None,
        }
    }

    fn absorb_headers(
        &mut self,
        status: Option<u16>,
        short_ref: Option<&str>,
        trace_id: Option<&str>,
        cf_ray: Option<&str>,
    ) {
        if let Some(st) = status {
            self.http_status = Some(st);
        }
        if let Some(sr) = short_ref.filter(|s| !s.trim().is_empty()) {
            self.short_ref = Some(sr.trim().trim_start_matches('#').to_string());
        }
        if let Some(tid) = trace_id.filter(|s| !s.trim().is_empty()) {
            self.trace_id = Some(tid.trim().to_string());
        }
        if let Some(ray) = cf_ray.filter(|s| !s.trim().is_empty()) {
            self.cf_ray = Some(ray.trim().to_string());
        }
    }

    fn record_prepared_asset(&mut self, prepared: &PreparedLocalAsset) {
        let meta = self.asset_meta.get_or_insert_with(AssetMeta::default);
        meta.count = meta.count.saturating_add(1);
        meta.exts.push(prepared.orig_ext.clone());
        meta.converted = meta.converted || prepared.converted;
        meta.total_bytes = meta.total_bytes.saturating_add(prepared.size_bytes);
    }

    fn apply_asset_failure(&mut self, info: &AssetFailureInfo) {
        self.stage = Some(info.stage.to_string());
        if let Some(st) = info.http_status {
            self.http_status = Some(st);
        }
        if let Some(ray) = info.cf_ray.as_deref() {
            self.cf_ray = Some(ray.to_string());
        }
        self.error_class = Some(info.error_class.to_string());
        self.error_code = Some(info.error_code.to_string());
        let meta = self.asset_meta.get_or_insert_with(AssetMeta::default);
        if info.stage != "asset_r2_put" {
            meta.count = meta.count.saturating_add(1);
            if let Some(ext) = info.ext_hint.as_deref() {
                meta.exts.push(ext.to_string());
            }
            meta.converted = meta.converted || info.converted;
            meta.total_bytes = meta.total_bytes.saturating_add(info.total_bytes);
        }
        meta.local_err = Some(info.local_err.clone());
    }

    fn absorb_job_json(&mut self, job: &Value) {
        if let Some(jid) = job["job_id"].as_str().filter(|s| !s.trim().is_empty()) {
            self.job_id = Some(jid.trim().to_string());
        }
        if let Some(sr) = job["short_ref"].as_str().filter(|s| !s.trim().is_empty()) {
            self.short_ref = Some(sr.trim().trim_start_matches('#').to_string());
        }
        if let Some(m) = job["model"]
            .as_str()
            .or_else(|| job["requested_model"].as_str())
            .filter(|s| !s.trim().is_empty())
        {
            self.model = Some(m.trim().to_string());
        }
        if let Some(mod_) = job["modality"].as_str().filter(|s| !s.trim().is_empty()) {
            self.modality = Some(mod_.trim().to_ascii_lowercase());
        }
    }

    fn apply_structured_error(&mut self, raw_err: &str) {
        let structured = ensure_structured_error_envelope(raw_err);
        if let Ok(v) = serde_json::from_str::<Value>(&structured)
            && let Some(err) = v.get("error").and_then(Value::as_object)
        {
            if self.error_code.is_none()
                && let Some(code) = err.get("code").and_then(Value::as_str)
            {
                self.error_code = Some(code.to_string());
            }
            if self.error_class.is_none()
                && let Some(cls) = err.get("error_class").and_then(Value::as_str)
            {
                self.error_class = Some(cls.to_string());
            }
            if self.http_status.is_none()
                && let Some(st) = err.get("http_status").and_then(Value::as_u64)
                && let Ok(code16) = u16::try_from(st)
            {
                self.http_status = Some(code16);
            }
            if self.short_ref.is_none()
                && let Some(sr) = err.get("short_ref").and_then(Value::as_str)
            {
                self.short_ref = Some(sr.trim().trim_start_matches('#').to_string());
            }
            if self.trace_id.is_none()
                && let Some(tid) = err.get("trace_id").and_then(Value::as_str)
            {
                self.trace_id = Some(tid.trim().to_string());
            }
        }
        if self.stage.is_none() {
            self.stage = Some(if self.http_status.is_some() {
                "gateway_http".to_string()
            } else if matches!(
                self.error_class.as_deref(),
                Some("timeout" | "network_error")
            ) {
                "gateway_transport".to_string()
            } else {
                "local_error".to_string()
            });
        }
    }

    fn finish(self, host: Option<Host>, tool: &str, ok: bool) {
        let stage = self.stage.unwrap_or_else(|| {
            if ok {
                "completed".to_string()
            } else {
                "failed".to_string()
            }
        });
        let mut ev = BlackboxEvent::new(host, tool, stage, ok);
        ev.model = self.model;
        ev.modality = self.modality;
        ev.op = self.op;
        ev.http_status = self.http_status;
        ev.error_class = self.error_class;
        ev.error_code = self.error_code;
        ev.short_ref = self.short_ref;
        ev.job_id = self.job_id;
        ev.trace_id = self.trace_id;
        ev.cf_ray = self.cf_ray;
        ev.elapsed_ms = self.started.elapsed().as_millis() as u64;
        ev.auto_continue = self.auto_continue;
        ev.asset_meta = self.asset_meta;
        ev.download_host = self.download_host;
        blackbox::record(ev);
    }
}

/// 后端发版 2-3 秒容器重启期间零抖动重试：
/// - 仅针对瞬态 502/503/504 与非超时网络断连/EOF；
/// - 退避 1s -> 2s -> 4s（尊重 <=5s 的服务端 Retry-After）；
/// - `POST /v2/media/jobs` 携带确定性 Idempotency-Key，仅在非业务 502/503/504 或断连时重试 1 次。
fn send_with_restart_retry<F>(
    max_retries: usize,
    retry_structured_503: bool,
    op_label: &str,
    mut build_req: F,
) -> Result<ReadGatewayResponse, String>
where
    F: FnMut() -> Result<RequestBuilder, String>,
{
    let base_ms = gateway_retry_base_ms();
    for attempt in 0..=max_retries {
        let req = build_req()?;
        match req.send() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let short_ref = header_str(&resp, "X-TM-Short-Ref");
                let trace_id = header_str(&resp, "X-TM-Trace-Id");
                let cf_ray = header_str(&resp, "CF-Ray");
                let retry_after = header_str(&resp, "Retry-After");
                let retry_after_ms = parse_short_retry_after_ms(&resp);
                let bytes = match read_response_bytes_limited(resp, MAX_JSON_RESP_BYTES) {
                    Ok(b) => b,
                    Err(read_err) => {
                        if attempt < max_retries {
                            let delay = base_ms.saturating_mul(1u64 << attempt);
                            std::thread::sleep(Duration::from_millis(delay));
                            continue;
                        }
                        return Err(read_err);
                    }
                };
                let is_transient_http = match status {
                    502 | 504 => true,
                    503 => {
                        if retry_structured_503 {
                            true
                        } else {
                            serde_json::from_slice::<Value>(&bytes)
                                .ok()
                                .and_then(|v| {
                                    v.pointer("/error/code")
                                        .and_then(Value::as_str)
                                        .map(|s| !s.trim().is_empty())
                                })
                                != Some(true)
                        }
                    }
                    _ => false,
                };
                if is_transient_http && attempt < max_retries {
                    let default_delay = base_ms.saturating_mul(1u64 << attempt);
                    let delay = if base_ms >= 1_000 {
                        retry_after_ms.unwrap_or(default_delay)
                    } else {
                        default_delay
                    };
                    std::thread::sleep(Duration::from_millis(delay));
                    continue;
                }
                return Ok(ReadGatewayResponse {
                    status,
                    short_ref,
                    trace_id,
                    cf_ray,
                    retry_after,
                    bytes,
                });
            }
            Err(err) => {
                if !err.is_timeout() && attempt < max_retries {
                    let delay = base_ms.saturating_mul(1u64 << attempt);
                    std::thread::sleep(Duration::from_millis(delay));
                    continue;
                }
                return Err(format_v2_transport_error(&err, op_label));
            }
        }
    }
    unreachable!()
}

/// 校验 302 边缘下载重定向目标：
/// - 默认仅放行 `https://media.token-matrix.com`（端口 443）；
/// - 支持环境变量 `TM_MEDIA_ALLOWED_DOWNLOAD_HOST` 逗号分隔白名单（如 `media-staging.token-matrix.com` 或本地测试 `127.0.0.1:45678`）；
/// - 非回环主机强制 HTTPS，禁止 userinfo 与未授权域名。
pub(super) fn validate_download_redirect_target(
    target: &Url,
    allowed_hosts_env: Option<&str>,
) -> Result<(), String> {
    if !target.username().is_empty() || target.password().is_some() {
        return Err("安全策略拦截：下载重定向目标禁止携带认证信息。".into());
    }
    let Some(host) = target.host_str() else {
        return Err("安全策略拦截：下载重定向缺少有效主机名。".into());
    };
    let host_lower = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    let scheme = target.scheme();
    let port = target.port_or_known_default();

    // 1. Built-in default edge host: strictly HTTPS :443
    if host_lower == DEFAULT_ALLOWED_DOWNLOAD_HOST {
        if scheme == "https" && port == Some(443) {
            return Ok(());
        }
        return Err("安全策略拦截：默认边缘下载域名仅允许 HTTPS 443。".into());
    }

    // 2. Explicit env allowlist (staging / local mock tests)
    if let Some(raw_list) = allowed_hosts_env {
        for raw_entry in raw_list.split(',') {
            let entry = raw_entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (allowed_host, allowed_port) = parse_allowed_host_entry(entry);
            let allowed_clean = allowed_host
                .trim_matches(|c| c == '[' || c == ']')
                .to_ascii_lowercase();
            if host_lower != allowed_clean {
                continue;
            }
            if let Some(expected_port) = allowed_port
                && port != Some(expected_port)
            {
                continue;
            }
            let is_lb = is_loopback_host(&host_lower);
            if scheme == "https" || (is_lb && scheme == "http") {
                return Ok(());
            }
            return Err(format!(
                "安全策略拦截：非本地回环下载目标 '{host_lower}' 必须使用 HTTPS。"
            ));
        }
    }

    Err(format!(
        "安全策略拦截：拒绝重定向至未授权下载域名 '{host_lower}'。"
    ))
}

fn parse_allowed_host_entry(entry: &str) -> (&str, Option<u16>) {
    let trimmed = entry
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("");
    if trimmed.starts_with('[') {
        if let Some(end) = trimmed.find(']') {
            let h = &trimmed[..=end];
            let rest = &trimmed[end + 1..];
            let port = rest.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
            return (h, port);
        }
        return (trimmed, None);
    }
    if let Some((h, p)) = trimmed.rsplit_once(':')
        && !p.is_empty()
        && p.bytes().all(|b| b.is_ascii_digit())
    {
        return (h, p.parse::<u16>().ok());
    }
    (trimmed, None)
}

/// 自定义重定向策略：
/// - Hop 1 停在 3xx，把 `Location` 交给显式跳转处理器做域名校验与跨 Host 剥离敏感头；
/// - Hop 2 禁止再次跳转（最多 1 跳）。
fn build_stop_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| attempt.stop())
}

fn build_reject_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        attempt.error("安全策略拦截：边缘下载最多允许 1 跳重定向")
    })
}

struct V2Gateway {
    creds: ResolvedCredentials,
    gateway_url: Url,
    api_client: Client,
    hop1_download_client: Client,
}

impl V2Gateway {
    fn new(creds: ResolvedCredentials) -> Result<Self, String> {
        let gateway_url = Url::parse(&creds.gateway_base_url)
            .map_err(|_| "网关地址格式无效，请检查安装助手配置。".to_string())?;
        let ok_scheme = gateway_url.scheme() == "https"
            || (gateway_url.scheme() == "http" && is_loopback_url(&creds.gateway_base_url));
        if !ok_scheme
            || gateway_url.path() != "/"
            || gateway_url.query().is_some()
            || gateway_url.fragment().is_some()
            || !gateway_url.username().is_empty()
            || gateway_url.password().is_some()
        {
            return Err("安全策略拦截：网关地址必须为本机已配置的 HTTPS 根地址。".into());
        }

        let ua = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
        let is_lb = is_loopback_url(&creds.gateway_base_url);

        let mut api_builder = Client::builder()
            .user_agent(&ua)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60));
        let mut hop1_builder = Client::builder()
            .user_agent(&ua)
            .redirect(build_stop_redirect_policy())
            .timeout(Duration::from_secs(120));
        if is_lb {
            api_builder = api_builder.no_proxy();
            hop1_builder = hop1_builder.no_proxy();
        }
        Ok(Self {
            creds,
            gateway_url,
            api_client: api_builder
                .build()
                .map_err(|e| format!("初始化网关客户端失败：{e}"))?,
            hop1_download_client: hop1_builder
                .build()
                .map_err(|e| format!("初始化下载客户端失败：{e}"))?,
        })
    }

    fn owner(&self) -> Result<[u8; 32], String> {
        let key = self.creds.api_key_required()?;
        Ok(Sha256::new()
            .chain_update(self.creds.gateway_base_url.as_bytes())
            .chain_update([0])
            .chain_update(key.as_bytes())
            .finalize()
            .into())
    }

    fn owner_tag(&self) -> Result<String, String> {
        Ok(hex_prefix(&self.owner()?, 8))
    }

    fn request(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        tool: &str,
        op: &str,
    ) -> Result<RequestBuilder, String> {
        let url = format!("{}{}", self.creds.gateway_base_url, endpoint);
        let key = self.creds.api_key_required()?;
        let req = self.api_client.request(method, &url).bearer_auth(key);
        Ok(attach_mcp_headers(
            req,
            &url,
            &self.creds.gateway_base_url,
            tool,
            op,
        ))
    }

    fn download_request(&self, endpoint: &str) -> Result<RequestBuilder, String> {
        let url = format!("{}{}", self.creds.gateway_base_url, endpoint);
        let key = self.creds.api_key_required()?;
        let req = self.hop1_download_client.get(&url).bearer_auth(key);
        Ok(attach_mcp_headers(
            req,
            &url,
            &self.creds.gateway_base_url,
            "media_download",
            "artifact",
        ))
    }

    fn send_edge_download_hop2(&self, target: &Url, timeout: Duration) -> Result<Response, (String, &'static str, &'static str)> {
        let ua = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
        let mut builder = Client::builder()
            .user_agent(ua)
            .redirect(build_reject_redirect_policy())
            .timeout(timeout);
        if is_loopback_url(target.as_str()) {
            builder = builder.no_proxy();
        }
        let edge_client = builder.build().map_err(|e| {
            (
                format!("初始化边缘下载客户端失败：{e}"),
                "local_error",
                "EDGE_CLIENT_INIT_FAILED",
            )
        })?;
        // 严格构造干净请求：绝不附带 Authorization、X-Api-Key 或任何 X-TM-* 头！
        edge_client.get(target.clone()).send().map_err(|e| {
            let (cls, code) = if e.is_timeout() {
                ("timeout", "EDGE_DOWNLOAD_TIMEOUT")
            } else if e.is_redirect() {
                ("security_blocked", "EDGE_REDIRECT_LIMIT")
            } else {
                ("network_error", "EDGE_DOWNLOAD_NETWORK_ERROR")
            };
            (format_v2_transport_error(&e, "从边缘存储下载成品"), cls, code)
        })
    }
}

fn read_response_bytes_limited(resp: Response, limit: u64) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    resp.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取网关响应失败：{e}"))?;
    Ok(buf)
}

fn header_str(resp: &Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

#[allow(clippy::too_many_arguments)]
fn build_error_envelope(
    code: &str,
    http_status: Option<u16>,
    error_class: &str,
    user_message: &str,
    billing_note: &str,
    suggested_action: &str,
    fallback_models: Vec<Value>,
    short_ref: Option<&str>,
    retryable: bool,
    trace_id: Option<&str>,
    retry_after: Option<&str>,
) -> String {
    let mut summary_lines = vec![
        format!("原因：{user_message}"),
        format!("扣费：{billing_note}"),
        format!("建议：{suggested_action}"),
    ];
    if !fallback_models.is_empty() {
        let alts: Vec<String> = fallback_models
            .iter()
            .filter_map(|m| {
                let id = m["model"].as_str()?;
                let dn = m.get("display_name").and_then(Value::as_str);
                let price = m.get("from_cny").and_then(Value::as_str);
                Some(match (dn, price) {
                    (Some(name), Some(p)) if !name.eq_ignore_ascii_case(id) => {
                        format!("{name} (`{id}`, ¥{p}起)")
                    }
                    (_, Some(p)) => format!("`{id}` (¥{p}起)"),
                    (Some(name), None) if !name.eq_ignore_ascii_case(id) => {
                        format!("{name} (`{id}`)")
                    }
                    _ => format!("`{id}`"),
                })
            })
            .collect();
        if !alts.is_empty() {
            summary_lines.push(format!("备选模型：{}", alts.join(" / ")));
        }
    }
    if let Some(sr) = short_ref {
        summary_lines.push(format!("查询短码：{sr}"));
    }
    summary_lines.push(format!("约束：{AGENT_ERROR_DIRECTIVE}"));

    let mut error_obj = json!({
        "code": code,
        "http_status": http_status,
        "error_class": error_class,
        "user_message": user_message,
        "billing_note": billing_note,
        "suggested_action": suggested_action,
        "fallback_models": fallback_models,
        "short_ref": short_ref,
        "retryable": retryable,
    });
    if let Some(tid) = trace_id {
        error_obj["trace_id"] = json!(tid);
    }
    if let Some(ra) = retry_after {
        error_obj["retry_after_sec"] = json!(ra);
    }

    json!({
        "ok": false,
        "error": error_obj,
        "agent_directive": AGENT_ERROR_DIRECTIVE,
        "summary": summary_lines.join("\n"),
    })
    .to_string()
}

/// 标准化网络传输错误（本地超时 vs 网络中断），输出统一结构化报错与 `agent_directive`。
fn format_v2_transport_error(err: &reqwest::Error, op_label: &str) -> String {
    if err.is_timeout() {
        build_error_envelope(
            "request_timeout",
            None,
            "timeout",
            &format!("{op_label}时等待响应超时（并非平台永久不可用）。"),
            "若服务端尚未成功出片则不会扣费；可先用 media_status 确认是否已生成完成。",
            "请直接调用 media_status() 查询最近任务或稍后重试，勿盲目重复下单，也无需排查网页端或本地 API Key。",
            Vec::new(),
            None,
            true,
            None,
            None,
        )
    } else {
        build_error_envelope(
            "network_error",
            None,
            "network_error",
            &format!("{op_label}时网络连接中断或无法连接到 Token Matrix 网关（并非缺少第三方 API Key）。"),
            "若请求未送达或服务端尚未成功出片则不会扣费；如已提交生成任务可先用 media_status() 核实。",
            "请先调用 media_status() 检查最近任务状态，或确认本机网络通畅后稍后重试。",
            Vec::new(),
            None,
            true,
            None,
            None,
        )
    }
}

/// 确保任何工具错误（包含本地参数/素材校验失败、缺失凭证、老版 v1 报错、未知工具等）均封装为统一结构化报错并注入 `agent_directive`。
pub fn ensure_structured_error_envelope(raw_err: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw_err)
        && v.get("ok") == Some(&Value::Bool(false))
        && v.get("error").is_some_and(Value::is_object)
        && v.get("agent_directive").is_some_and(Value::is_string)
    {
        return raw_err.to_string();
    }

    let trimmed = raw_err.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (code, http_status, error_class, billing_note, suggested_action, retryable) = if lower
        .contains("no token matrix api key")
        || lower.contains("http 401")
        || trimmed.contains("认证失败")
    {
        (
            "unauthorized",
            if lower.contains("http 401") {
                Some(401)
            } else {
                None
            },
            "auth_error",
            "本次未扣费。",
            "请通过 Token Matrix 安装助手刷新登录或检查 Token Matrix 控制台密钥，无需配置任何第三方独立 API Key。",
            false,
        )
    } else if trimmed.contains("结果未确认") {
        (
            "uncertain_state",
            None,
            "timeout",
            "受理状态尚未确认，若服务端未成功出片则不会扣费；请先查单核实，切勿盲目重复提交。",
            "请按提示查单确认原任务状态，勿重复下单，也无需排查网页端或本地 API Key。",
            true,
        )
    } else if trimmed.contains("超时") || lower.contains("timeout") {
        (
            "request_timeout",
            if lower.contains("http 408") {
                Some(408)
            } else {
                None
            },
            "timeout",
            "若服务端尚未成功出片则不会扣费；可先用 media_status 确认是否已生成完成。",
            "请直接调用 media_status() 查询最近任务或稍后重试。",
            true,
        )
    } else if trimmed.contains("余额不足") || lower.contains("http 402") {
        (
            "insufficient_balance",
            if lower.contains("http 402") {
                Some(402)
            } else {
                None
            },
            "billing_error",
            "本次未扣费。",
            "请前往 Token Matrix 充值模型钱包，或改用更低价的平替模型重试。",
            false,
        )
    } else if lower.starts_with("unknown tool:") {
        (
            "unknown_tool",
            None,
            "client_4xx",
            "本次未扣费。",
            "请仅调用 tools/list 返回的工具（media_catalog / media_generate / media_status）。",
            false,
        )
    } else {
        (
            "local_validation_error",
            None,
            "local_error",
            "本次未扣费。",
            "请按上述原因调整输入参数或本地素材后重试。",
            false,
        )
    };

    let user_message = if trimmed.is_empty() {
        "多模态工具执行未能完成。".to_string()
    } else {
        trimmed.to_string()
    };

    build_error_envelope(
        code,
        http_status,
        error_class,
        &user_message,
        billing_note,
        suggested_action,
        Vec::new(),
        None,
        retryable,
        None,
        None,
    )
}

/// 标准化 7 类有温度可自救报错格式化：
/// - 统一封装 `ok: false`、`error: { code, http_status, error_class, user_message, billing_note, suggested_action, fallback_models, short_ref, retryable }` 与 `agent_directive`；
/// - 透传服务端 `billing_note`、`user_message`、`suggested_action`、`fallback_models` 与 `#short_ref`；
/// - 绝不透传上游供应商 URL 或密钥；
/// - 遵循 PRD v1.5 零门槛规范（无 ¥50/7天门槛文案）。
pub(super) fn format_v2_structured_error(
    http_status: Option<u16>,
    body: Option<&Value>,
    header_short_ref: Option<&str>,
    header_trace_id: Option<&str>,
    retry_after: Option<&str>,
    api_key: Option<&str>,
) -> String {
    let err_obj = body
        .and_then(|b| b.get("error").filter(|e| e.is_object()))
        .or_else(|| body.filter(|b| b.get("code").is_some() || b.get("user_message").is_some()));

    let code = err_obj
        .and_then(|e| e.get("code").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match http_status {
            Some(400) => "invalid_spec_or_input",
            Some(401) => "unauthorized",
            Some(402) => "insufficient_balance",
            Some(403) => "channel_unavailable",
            Some(404) => "not_found",
            Some(408) => "request_timeout",
            Some(409) => "conflict",
            Some(413) => "payload_too_large",
            Some(422) => "content_policy_blocked",
            Some(429) => "rate_limited",
            Some(500 | 502 | 503) => "model_busy_or_unavailable",
            Some(504) => "request_timeout",
            _ => "gateway_error",
        });

    let error_class = err_obj
        .and_then(|e| e.get("error_class").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match (code, http_status) {
            ("unauthorized", _) | (_, Some(401)) => "auth_error",
            ("insufficient_balance", _) | (_, Some(402)) => "billing_error",
            ("content_policy_blocked", _) | (_, Some(422)) => "safety_rejected",
            ("request_timeout", _) | (_, Some(408 | 504)) => "timeout",
            ("concurrency_limited" | "rate_limited", _) | (_, Some(429)) => "rate_limit",
            ("safety_banned" | "channel_unavailable", _) | (_, Some(403)) => "permission_or_channel",
            ("invalid_spec_or_input" | "payload_too_large" | "not_found", _)
            | (_, Some(400 | 404 | 409 | 413)) => "client_4xx",
            _ => "upstream_5xx",
        });

    let raw_billing = err_obj
        .and_then(|e| e.get("billing_note").and_then(Value::as_str))
        .map(|s| sanitize_upstream_detail(s, api_key))
        .filter(|s| !s.is_empty());

    let billing_note = raw_billing.unwrap_or_else(|| match (code, http_status) {
        ("request_timeout", _) | (_, Some(408 | 504)) => {
            "若服务端尚未成功出片则不会扣费；可先用 media_status 确认是否已生成完成。".to_string()
        }
        ("model_busy_or_unavailable" | "artifact_verification_failed", _)
        | (_, Some(500 | 502 | 503)) => {
            "本次未扣费，如有预占资金已全额退还至您的模型钱包。".to_string()
        }
        ("content_policy_blocked", _) | (_, Some(422)) => {
            "本次任务未通过内容安全审核（是否收取 ¥0.10 审核处理费或按实扣以服务端账单为准）。".to_string()
        }
        _ => "本次未扣费。".to_string(),
    });

    let raw_user_msg = err_obj
        .and_then(|e| {
            e.get("user_message")
                .or_else(|| e.get("message"))
                .and_then(Value::as_str)
        })
        .map(|s| sanitize_upstream_detail(s, api_key))
        .filter(|s| !s.is_empty());

    let user_message = raw_user_msg.unwrap_or_else(|| match (code, http_status) {
        ("request_timeout", _) | (_, Some(408 | 504)) => {
            "本次请求等待响应超时（并非平台永久不可用）。".to_string()
        }
        ("unauthorized", _) | (_, Some(401)) => "Token Matrix 凭证未生效或已失效。".to_string(),
        ("insufficient_balance", _) | (_, Some(402)) => {
            "模型钱包余额不足以启动本次创作。".to_string()
        }
        ("content_policy_blocked", _) | (_, Some(422)) => {
            "请求内容未通过内容安全策略审核，生成未能完成。".to_string()
        }
        ("invalid_spec_or_input", _) | (_, Some(400)) => {
            "输入参数或参考素材不符合该模型规格要求。".to_string()
        }
        ("payload_too_large", _) | (_, Some(413)) => {
            "上传素材体积超过限制，请压缩素材或减少输入文件数量。".to_string()
        }
        ("concurrency_limited" | "rate_limited", _) | (_, Some(429)) => {
            "当前请求较频繁或并发已达上限，请稍后再试。".to_string()
        }
        ("safety_banned", _) => "当前账号多模态能力处于临时冷却或受限状态。".to_string(),
        ("channel_unavailable", _) | (_, Some(403)) => {
            "该模型或功能通道当前暂不可用（已临时关闭或当前账号无权限）。".to_string()
        }
        ("model_busy_or_unavailable", _) | (_, Some(500 | 502 | 503)) => {
            "当前模型通道临时拥堵或暂不可用，生成未能完成。".to_string()
        }
        ("artifact_verification_failed", _) => {
            "成品校验未通过，系统已自动中止交付。".to_string()
        }
        ("not_found", _) | (_, Some(404)) => {
            "未找到对应模型或任务记录，请确认模型 ID 或任务编号是否正确。".to_string()
        }
        _ => match http_status {
            Some(st) => format!("网关返回错误（HTTP {st}），请求未能完成。"),
            None => "多模态任务执行失败。".to_string(),
        },
    });

    let suggested_action = err_obj
        .and_then(|e| e.get("suggested_action").and_then(Value::as_str))
        .map(|s| sanitize_upstream_detail(s, api_key))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match (code, http_status) {
            ("request_timeout", _) | (_, Some(408 | 504)) => {
                "直接调用 media_status() 查询最近任务确认是否已生成完成，或稍后重试。".to_string()
            }
            ("unauthorized", _) | (_, Some(401)) => {
                "请通过 Token Matrix 安装助手刷新登录或检查 Token Matrix 控制台密钥，无需配置任何第三方独立 API Key。".to_string()
            }
            ("insufficient_balance", _) | (_, Some(402)) => {
                "请充值模型钱包，或改用下方更低价的平替模型重试。".to_string()
            }
            ("content_policy_blocked", _) | (_, Some(422)) => {
                "请调整提示词或参考素材（避开敏感词、受限人物或品牌标识）后重试。".to_string()
            }
            ("invalid_spec_or_input", _) | (_, Some(400)) => {
                "请按要求调整参数或素材，或调用 media_catalog 查看该模型支持的分辨率、时长与素材限制后重试。".to_string()
            }
            ("concurrency_limited" | "rate_limited", _) | (_, Some(429)) => {
                "请等待数秒后重试，无需重新上传本地素材。".to_string()
            }
            ("channel_unavailable", _) | (_, Some(403)) => {
                "请询问用户是否切换下方备选平替模型，或调用 media_catalog 查看当前可用模型。".to_string()
            }
            ("model_busy_or_unavailable" | "artifact_verification_failed", _)
            | (_, Some(500 | 502 | 503)) => {
                "可询问用户是否切换下方同档畅通平替模型重试（无需重新上传素材），或稍后再试。".to_string()
            }
            _ => "请根据上述提示调整参数后重试，如需客服协助可提供查询短码。".to_string(),
        });

    let retryable = err_obj
        .and_then(|e| e.get("retryable").and_then(Value::as_bool))
        .unwrap_or_else(|| {
            matches!(
                code,
                "request_timeout"
                    | "concurrency_limited"
                    | "rate_limited"
                    | "model_busy_or_unavailable"
                    | "artifact_verification_failed"
            ) || matches!(http_status, Some(408 | 429 | 500 | 502 | 503 | 504))
        });

    let short_ref_raw = err_obj
        .and_then(|e| e.get("short_ref").and_then(Value::as_str))
        .or_else(|| body.and_then(|b| b.get("short_ref").and_then(Value::as_str)))
        .or(header_short_ref)
        .map(|s| s.trim().trim_start_matches('#'))
        .filter(|s| !s.is_empty());
    let short_ref_display = short_ref_raw.map(|s| format!("#{s}"));

    let trace_id = err_obj
        .and_then(|e| e.get("trace_id").and_then(Value::as_str))
        .or(header_trace_id)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let fallback_models: Vec<Value> = err_obj
        .and_then(|e| e.get("fallback_models").and_then(Value::as_array))
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let obj = m.as_object()?;
                    let model = obj.get("model")?.as_str()?.trim();
                    if model.is_empty() {
                        return None;
                    }
                    let mut entry = Map::new();
                    entry.insert("model".into(), json!(model));
                    if let Some(dn) = obj.get("display_name").and_then(Value::as_str) {
                        entry.insert("display_name".into(), json!(dn));
                    }
                    if let Some(fc) = obj.get("from_cny") {
                        entry.insert("from_cny".into(), fc.clone());
                    }
                    if let Some(eta) = obj.get("typical_eta_sec") {
                        entry.insert("typical_eta_sec".into(), eta.clone());
                    }
                    Some(Value::Object(entry))
                })
                .collect()
        })
        .unwrap_or_default();

    build_error_envelope(
        code,
        http_status,
        error_class,
        &user_message,
        &billing_note,
        &suggested_action,
        fallback_models,
        short_ref_display.as_deref(),
        retryable,
        trace_id,
        retry_after,
    )
}

fn sanitize_filename_segment(raw: &str, fallback: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    let safe = trimmed.replace("..", "-");
    if safe.is_empty() {
        fallback.to_string()
    } else {
        safe
    }
}

fn sanitize_short_ref(raw: Option<&str>, job_id: &str) -> String {
    if let Some(sr) = raw {
        let clean: String = sr
            .trim()
            .trim_start_matches('#')
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect();
        if !clean.is_empty() {
            return clean;
        }
    }
    let tail: String = job_id
        .chars()
        .rev()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if tail.is_empty() {
        "media".to_string()
    } else {
        tail
    }
}

/// 解析默认永久落盘目录：`~/TokenMatrix/media/YYYY-MM-DD/`（Windows 为 `%USERPROFILE%\TokenMatrix\media\YYYY-MM-DD\`），
/// 或显式传入的 `output_dir`。
pub(super) fn resolve_v2_output_dir(output_dir: Option<&str>) -> Result<PathBuf, String> {
    let dir = match output_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => clean_and_resolve_local_path(custom)?,
        None => {
            let home = current_home_dir().ok_or_else(|| "无法解析用户主目录。".to_string())?;
            let now = OffsetDateTime::now_utc();
            let date_folder = format!(
                "{:04}-{:02}-{:02}",
                now.year(),
                now.month() as u8,
                now.day()
            );
            home.join("TokenMatrix").join("media").join(date_folder)
        }
    };
    fs::create_dir_all(&dir)
        .map_err(|e| format!("创建媒体保存目录 '{}' 失败：{e}", dir.display()))?;
    fs::canonicalize(&dir).or(Ok(dir))
}

fn build_unique_artifact_path(
    dir: &Path,
    model: &str,
    short_ref: &str,
    role_suffix: Option<&str>,
    ext: &str,
) -> PathBuf {
    let now = OffsetDateTime::now_utc();
    let hhmm = format!("{:02}{:02}", now.hour(), now.minute());
    let model_slug = sanitize_filename_segment(model, "media", 32);
    let ref_slug = sanitize_short_ref(Some(short_ref), short_ref);
    let ext_clean = sanitize_filename_segment(ext, "bin", 8);
    let suffix = role_suffix
        .filter(|s| !s.is_empty())
        .map(|s| format!("-{s}"))
        .unwrap_or_default();

    let base_name = format!("{hhmm}-{model_slug}-{ref_slug}{suffix}.{ext_clean}");
    let first = dir.join(&base_name);
    if !first.exists() {
        return first;
    }
    for n in 2..=999u32 {
        let candidate = dir.join(format!(
            "{hhmm}-{model_slug}-{ref_slug}{suffix}-{n}.{ext_clean}"
        ));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!(
        "{hhmm}-{model_slug}-{ref_slug}{suffix}-{}.{ext_clean}",
        now_epoch_millis()
    ))
}

fn format_duration_mmss(duration_ms: Option<u64>, duration_sec: Option<u64>) -> Option<String> {
    let total_secs = duration_sec.or_else(|| duration_ms.map(|ms| (ms + 500) / 1000))?;
    if total_secs == 0 {
        return None;
    }
    Some(format!("{:02}:{:02}", total_secs / 60, total_secs % 60))
}

fn is_active_job_status(status: &str) -> bool {
    matches!(status, "queued" | "running" | "materializing")
}

fn is_preview_artifact(art: &Value) -> bool {
    let role = art["role"].as_str().unwrap_or("").to_ascii_lowercase();
    let modality = art["modality"].as_str().unwrap_or("").to_ascii_lowercase();
    let mime = art["mime_type"].as_str().unwrap_or("").to_ascii_lowercase();
    role.contains("preview")
        || role.contains("thumbnail")
        || modality == "image"
        || mime.starts_with("image/")
}

fn extract_settled_cny(job: &Value) -> Option<String> {
    let billing = job.get("billing")?;
    for key in ["charged_cny", "list_price_cny", "reserved_cny"] {
        if let Some(s) = billing.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn format_cny_display(raw: &str) -> String {
    if let Ok(v) = raw.trim().parse::<f64>() {
        if (v * 100.0).fract().abs() < 1e-6 {
            return format!("¥{v:.2}");
        }
        return format!("¥{v:.4}");
    }
    format!("¥{}", raw.trim())
}

fn infer_asset_role(modality: &str, operation: &str, ext: &str, index: usize) -> &'static str {
    if matches!(ext, "mp4" | "mov" | "webm") {
        return "source_video";
    }
    if matches!(ext, "mp3" | "wav" | "m4a" | "ogg" | "flac") {
        return "source_audio";
    }
    let op_lower = operation.to_ascii_lowercase();
    if op_lower.contains("first_last_frame") {
        return match index {
            0 => "first_frame",
            1 => "last_frame",
            _ => "reference_image",
        };
    }
    match modality {
        "video" => {
            if index == 0 {
                "first_frame"
            } else {
                "reference_image"
            }
        }
        "transcribe" => "source_audio",
        "enhance" => "source_image",
        _ => "reference_image",
    }
}

fn opt_top_or_extra_string(
    args: &Value,
    extra: Option<&Map<String, Value>>,
    key: &str,
) -> Option<String> {
    opt_string(args, key).or_else(|| {
        extra
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    })
}

/// 解析 `input_files` 中的上步任务产物引用：`mj_...`（默认序号 0）或 `mj_...#<n>`。
/// 若包含路径分隔符或文件后缀点号（如 `mj_photo.png`），视为普通本地文件而非任务 ID。
pub(super) fn parse_job_artifact_ref(raw: &str) -> Result<Option<(String, u64)>, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with("mj_") {
        return Ok(None);
    }
    let (job_part, idx_part) = match trimmed.split_once('#') {
        Some((j, i)) => (j, Some(i)),
        None => (trimmed, None),
    };
    let is_valid_job_id = job_part.len() > 3
        && job_part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !is_valid_job_id {
        if idx_part.is_some() {
            return Err(format!(
                "input_files 中的任务产物引用 '{trimmed}' 格式无效（期望 mj_... 或 mj_...#序号）。"
            ));
        }
        return Ok(None);
    }
    let artifact_index = match idx_part {
        None => 0u64,
        Some(idx_str) => idx_str.parse::<u64>().map_err(|_| {
            format!(
                "input_files 中的任务产物序号 '{trimmed}' 无效（期望非负整数，如 mj_01ABC#1）。"
            )
        })?,
    };
    Ok(Some((job_part.to_string(), artifact_index)))
}

fn infer_modality_and_operation(
    args: &Value,
    extra: Option<&Map<String, Value>>,
    has_input_assets: bool,
) -> (String, String) {
    let model = opt_string(args, "model").unwrap_or_default();
    let model_lower = model.to_ascii_lowercase();
    let explicit_modality = opt_string(args, "modality").map(|s| s.to_ascii_lowercase());
    let explicit_op = opt_top_or_extra_string(args, extra, "operation");
    let has_text = opt_top_or_extra_string(args, extra, "text").is_some();
    let has_lyrics = extra
        .and_then(|m| m.get("lyrics"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    let modality = explicit_modality.unwrap_or_else(|| {
        if let Some(op) = explicit_op.as_deref() {
            let op_l = op.to_ascii_lowercase();
            if op_l.starts_with("video") {
                return "video".into();
            }
            if op_l.starts_with("music") {
                return "music".into();
            }
            if op_l.contains("stt") || op_l.starts_with("transcribe") {
                return "transcribe".into();
            }
            if op_l.starts_with("audio") || op_l.contains("tts") {
                return "audio".into();
            }
            if op_l.starts_with("3d") || op_l.contains("model3d") {
                return "3d".into();
            }
            if op_l.starts_with("enhance") || op_l.contains("upscale") || op_l.contains("cutout") {
                return "enhance".into();
            }
        }
        if let Some((prefix, _)) = model_lower.split_once(':') {
            match prefix {
                "video" => return "video".into(),
                "image" => return "image".into(),
                "music" => return "music".into(),
                "tts" | "audio" => return "audio".into(),
                "asr" | "transcribe" => return "transcribe".into(),
                "3d" => return "3d".into(),
                "enhance" => return "enhance".into(),
                _ => {}
            }
        }
        if has_lyrics {
            return "music".into();
        }
        if args.get("duration_sec").is_some() || args.get("with_audio").is_some() {
            return "video".into();
        }
        if args.get("voice_id").is_some() || (has_text && args.get("prompt").is_none()) {
            return "audio".into();
        }
        "image".into()
    });

    let operation = explicit_op.unwrap_or_else(|| match modality.as_str() {
        "image" => {
            if has_input_assets {
                "image.edit".into()
            } else {
                "image.generate".into()
            }
        }
        "video" => {
            if has_input_assets {
                "video.image_to_video".into()
            } else {
                "video.generate".into()
            }
        }
        "audio" => "audio.tts".into(),
        "music" => "music.generate".into(),
        "transcribe" => "audio.stt".into(),
        "3d" => {
            if has_input_assets {
                "3d.image_to_3d".into()
            } else {
                "3d.generate".into()
            }
        }
        "enhance" => "enhance.upscale".into(),
        _ => "image.generate".into(),
    });

    (modality, operation)
}

impl super::MediaRuntime {
    /// `media_catalog` 工具：查询 `/v2/media/catalog`（支持按模态、关键词、全量与 TTS 音色查询）。
    pub fn v2_catalog(&self, args: &Value) -> Result<Value, String> {
        let mut trace = V2ToolTrace::new(Some("catalog"));
        trace.modality = opt_string(args, "modality")
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| s != "all");
        trace.model = opt_string(args, "voices_for_model");

        let creds = media_credentials(self.host);
        let api_key_opt = creds.api_key.clone();
        let gw = match V2Gateway::new(creds) {
            Ok(gw) => gw,
            Err(e) => {
                let redacted = redact_optional_secret(&e, api_key_opt.as_deref());
                trace.apply_structured_error(&redacted);
                trace.finish(self.host, "media_catalog", false);
                return Err(redacted);
            }
        };
        let res = self
            .v2_catalog_inner(&gw, args, &mut trace)
            .map_err(|e| redact_optional_secret(&e, api_key_opt.as_deref()));
        match &res {
            Ok(_) => {
                if trace.stage.is_none() {
                    trace.stage = Some("completed".to_string());
                }
                trace.finish(self.host, "media_catalog", true);
            }
            Err(err) => {
                trace.apply_structured_error(err);
                trace.finish(self.host, "media_catalog", false);
            }
        }
        res
    }

    fn v2_catalog_inner(
        &self,
        gw: &V2Gateway,
        args: &Value,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let modality = opt_string(args, "modality")
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| s != "all");
        let query = opt_string(args, "query");
        let all = opt_bool(args, "all").unwrap_or(false);
        let voices_for = opt_string(args, "voices_for_model");

        let mut qs = Vec::new();
        if let Some(m) = modality.as_deref() {
            qs.push(format!("modality={}", encode_path_segment(m)));
        }
        if let Some(vf) = voices_for.as_deref() {
            qs.push(format!("q={}", encode_path_segment(vf)));
            qs.push(format!("voices_for_model={}", encode_path_segment(vf)));
            qs.push("all=true".to_string());
        } else {
            if let Some(q) = query.as_deref() {
                qs.push(format!("q={}", encode_path_segment(q)));
            }
            if all {
                qs.push("all=true".to_string());
            }
        }

        let endpoint = if qs.is_empty() {
            "/v2/media/catalog".to_string()
        } else {
            format!("/v2/media/catalog?{}", qs.join("&"))
        };

        let res = send_with_restart_retry(3, true, "查询多模态目录", || {
            gw.request(reqwest::Method::GET, &endpoint, "media_catalog", "catalog")
        })?;
        let status = res.status;
        trace.absorb_headers(
            Some(status),
            res.short_ref.as_deref(),
            res.trace_id.as_deref(),
            res.cf_ray.as_deref(),
        );
        let parsed_opt = serde_json::from_slice::<Value>(&res.bytes).ok();

        if !(200..300).contains(&status) {
            trace.stage = Some("gateway_http".to_string());
            return Err(format_v2_structured_error(
                Some(status),
                parsed_opt.as_ref(),
                res.short_ref.as_deref(),
                res.trace_id.as_deref(),
                res.retry_after.as_deref(),
                gw.creds.api_key.as_deref(),
            ));
        }
        let parsed = parsed_opt
            .ok_or_else(|| format!("多模态目录响应格式无效（HTTP {status}）。"))?;

        if let Some(target_model) = voices_for {
            if let Some(voices) = parsed.get("voices") {
                return Ok(json!({
                    "model": target_model,
                    "voices": voices,
                }));
            }
            if let Some(models) = parsed.get("models").and_then(Value::as_array)
                && let Some(found) = models.iter().find(|m| {
                    m["model"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&target_model))
                })
            {
                let voices = found
                    .get("voices")
                    .or_else(|| found.pointer("/capability_manifest/voices"))
                    .or_else(|| found.pointer("/capability_manifest/params_schema/voice_id"))
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                return Ok(json!({
                    "model": found["model"],
                    "display_name": found["display_name"],
                    "voices": voices,
                }));
            }
            return Ok(json!({
                "model": target_model,
                "voices": [],
                "note": "未找到该模型的音色列表，请先调用 media_catalog(modality=\"audio\") 查看可用配音模型。"
            }));
        }

        Ok(parsed)
    }

    /// `media_generate` 工具：统一多模态生成/编辑/配音/音乐/转写/3D。
    pub fn v2_generate(
        &self,
        args: &Value,
        progress: Option<ProgressCallback<'_>>,
    ) -> Result<Value, String> {
        let mut trace = V2ToolTrace::new(None);
        trace.model = opt_string(args, "model");
        trace.modality = opt_string(args, "modality").map(|s| s.to_ascii_lowercase());
        trace.op = opt_string(args, "operation");

        let creds = media_credentials(self.host);
        let api_key_opt = creds.api_key.clone();
        let gw = match V2Gateway::new(creds) {
            Ok(gw) => gw,
            Err(e) => {
                let redacted = redact_optional_secret(&e, api_key_opt.as_deref());
                trace.apply_structured_error(&redacted);
                trace.finish(self.host, "media_generate", false);
                return Err(redacted);
            }
        };
        let res = self
            .v2_generate_inner(&gw, args, progress, &mut trace)
            .map_err(|e| redact_optional_secret(&e, api_key_opt.as_deref()));
        match &res {
            Ok(val) => {
                if val.get("needs_confirmation").and_then(Value::as_bool) == Some(true) {
                    trace.stage = Some("needs_confirmation".to_string());
                } else if val.get("auto_continue").and_then(Value::as_bool) == Some(true) {
                    trace.auto_continue = trace.auto_continue.saturating_add(1).max(1);
                    trace.stage = Some("auto_continue".to_string());
                } else if trace.stage.is_none() {
                    trace.stage = Some("completed".to_string());
                }
                trace.absorb_job_json(val);
                trace.finish(self.host, "media_generate", true);
            }
            Err(err) => {
                trace.apply_structured_error(err);
                trace.finish(self.host, "media_generate", false);
            }
        }
        res
    }

    fn v2_generate_inner(
        &self,
        gw: &V2Gateway,
        args: &Value,
        progress: Option<ProgressCallback<'_>>,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let owner = gw.owner()?;
        let extra_opt = opt_object(args, "extra_params")?;
        let output_dir_opt = opt_top_or_extra_string(args, extra_opt, "output_dir");
        let max_price_opt = opt_top_or_extra_string(args, extra_opt, "max_price_cny");
        let quote_id_opt = opt_string(args, "quote_id");
        let explicit_idemp = extra_opt
            .and_then(|m| m.get("idempotency_key").and_then(Value::as_str))
            .map(ToString::to_string);

        // 若用户仅传 quote_id（确认报价后的续提），从会话缓存复用原请求体，保证前后端严格一致。
        let only_quote_submit = quote_id_opt.is_some()
            && opt_string(args, "model").is_none()
            && opt_string(args, "prompt").is_none()
            && opt_top_or_extra_string(args, extra_opt, "text").is_none()
            && opt_top_or_extra_string(args, extra_opt, "lyrics").is_none()
            && opt_string_array(args, "input_files")?.is_empty()
            && opt_string(args, "input_job_id").is_none();

        let (payload, effective_output_dir) = if only_quote_submit {
            let qid = quote_id_opt.as_deref().unwrap();
            let (mut cached_payload, cached_dir, _) = self
                .v2
                .find_quote(qid, owner)
                .ok_or_else(|| {
                    "当前会话未找到该 quote_id 对应的原始请求，请附带完整参数与 quote_id 重新调用 media_generate。".to_string()
                })?;
            cached_payload["execution"]["quote_id"] = json!(qid);
            if let Some(max_p) = max_price_opt {
                cached_payload["execution"]["max_price_cny"] = json!(max_p);
            }
            if let Some(m) = cached_payload["model"].as_str() {
                trace.model = Some(m.to_string());
            }
            if let Some(op) = cached_payload["operation"].as_str() {
                trace.op = Some(op.to_string());
            }
            (cached_payload, output_dir_opt.or(cached_dir))
        } else {
            let built = self.build_v2_job_payload(gw, args, trace)?;
            (built, output_dir_opt)
        };

        let canonical_body =
            serde_json::to_vec(&payload).map_err(|e| format!("序列化生成请求失败：{e}"))?;
        let (idempotency_key, body_hash) = self.v2.next_idempotency_key(
            owner,
            &canonical_body,
            quote_id_opt.as_deref(),
            explicit_idemp.as_deref(),
        );

        let wait_secs = if progress.is_some() {
            progress_wait_secs()
        } else {
            no_progress_wait_secs()
        };

        let req_timeout = Duration::from_secs(wait_secs.saturating_add(5).min(45));
        let started = Instant::now();
        let res = send_with_restart_retry(1, false, "提交多模态任务", || {
            Ok(gw
                .request(reqwest::Method::POST, "/v2/media/jobs", "media_generate", "generate")?
                .timeout(req_timeout)
                .header("Content-Type", "application/json")
                .header("Idempotency-Key", &idempotency_key)
                .header("Prefer", format!("wait={wait_secs}"))
                .body(canonical_body.clone()))
        })?;

        let status = res.status;
        let hdr_short_ref = res.short_ref;
        let hdr_trace_id = res.trace_id;
        let hdr_cf_ray = res.cf_ray;
        let retry_after = res.retry_after;
        trace.absorb_headers(
            Some(status),
            hdr_short_ref.as_deref(),
            hdr_trace_id.as_deref(),
            hdr_cf_ray.as_deref(),
        );
        let parsed_opt = serde_json::from_slice::<Value>(&res.bytes).ok();

        // 处理 409 price_confirmation_required / price_exceeded（遵循 v1.5 确认规则，无 ¥50/7天门槛文案）
        if status == 409
            && let Some(parsed) = parsed_opt.as_ref()
        {
            let err_code = parsed
                .pointer("/error/code")
                .or_else(|| parsed.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(err_code, "price_confirmation_required" | "price_exceeded") {
                let err_node = parsed.get("error").unwrap_or(parsed);
                let qid = err_node
                    .get("quote_id")
                    .or_else(|| parsed.get("quote_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let current_price = err_node
                    .get("current_price_cny")
                    .or_else(|| parsed.get("current_price_cny"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let pricing_summary = err_node
                    .get("pricing_summary")
                    .or_else(|| parsed.get("pricing_summary"))
                    .and_then(Value::as_str)
                    .map(|s| sanitize_upstream_detail(s, gw.creds.api_key.as_deref()));
                let billing_note = err_node
                    .get("billing_note")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_upstream_detail(s, gw.creds.api_key.as_deref()))
                    .unwrap_or_else(|| "本次尚未扣费，请确认价格后再提交。".to_string());
                let resolved_model = err_node
                    .get("model")
                    .or_else(|| parsed.get("model"))
                    .and_then(Value::as_str)
                    .or_else(|| payload["model"].as_str())
                    .unwrap_or("auto")
                    .to_string();

                if !qid.is_empty() {
                    self.v2.remember_quote(PendingV2Quote {
                        quote_id: qid.clone(),
                        owner,
                        payload: payload.clone(),
                        output_dir: effective_output_dir.clone(),
                        quoted_cny: current_price.clone(),
                        expires: Instant::now() + PENDING_QUOTE_TTL,
                    });
                }

                let price_text = current_price
                    .as_deref()
                    .map(format_cny_display)
                    .unwrap_or_else(|| "见下方报价明细".to_string());
                return Ok(json!({
                    "needs_confirmation": true,
                    "code": err_code,
                    "model": resolved_model,
                    "quote_id": qid,
                    "current_price_cny": current_price,
                    "pricing_summary": pricing_summary,
                    "billing_note": billing_note,
                    "instruction": format!(
                        "本次非图片任务实时报价为 {price_text}，请向用户展示模型与报价并征得明确同意后，再次调用 media_generate(quote_id=\"{qid}\") 确认提交。"
                    )
                }));
            }
        }

        if !(200..300).contains(&status) {
            trace.stage = Some("gateway_http".to_string());
            return Err(format_v2_structured_error(
                Some(status),
                parsed_opt.as_ref(),
                hdr_short_ref.as_deref(),
                hdr_trace_id.as_deref(),
                retry_after.as_deref(),
                gw.creds.api_key.as_deref(),
            ));
        }

        let parsed = parsed_opt
            .ok_or_else(|| format!("多模态网关返回数据无效（HTTP {status}）。"))?;

        if let Some(qid) = quote_id_opt.as_deref() {
            self.v2.forget_quote(qid);
        }

        let job = self.resolve_job_progress(gw, parsed, started, true, progress, trace)?;
        trace.absorb_job_json(&job);

        let job_status = job["status"].as_str().unwrap_or("");
        if matches!(job_status, "succeeded" | "canceled") {
            self.v2.advance_idempotency_gen(body_hash);
        }

        self.finalize_job_result(
            gw,
            &job,
            hdr_short_ref.as_deref(),
            hdr_trace_id.as_deref(),
            effective_output_dir.as_deref(),
            true,
            trace,
        )
    }

    fn build_v2_job_payload(
        &self,
        gw: &V2Gateway,
        args: &Value,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let extra = opt_object(args, "extra_params")?;
        let input_files = opt_string_array(args, "input_files")?;
        let input_job_id = opt_string(args, "input_job_id");
        let input_artifact_index = opt_u64(args, "input_artifact_index")?.unwrap_or(0);
        let has_inputs = !input_files.is_empty() || input_job_id.is_some();

        let (modality, operation) = infer_modality_and_operation(args, extra, has_inputs);
        let model = opt_string(args, "model").unwrap_or_else(|| match modality.as_str() {
            "image" => "auto".to_string(),
            other => format!("{other}:auto"),
        });
        trace.model = Some(model.clone());
        trace.modality = Some(modality.clone());
        trace.op = Some(operation.clone());

        let mut assets = Vec::new();
        let mut inferred_parent_job_id: Option<String> = None;
        for (idx, raw_ref) in input_files.iter().enumerate() {
            let trimmed = raw_ref.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((ref_job_id, ref_art_idx)) = parse_job_artifact_ref(trimmed)? {
                if inferred_parent_job_id.is_none() {
                    inferred_parent_job_id = Some(ref_job_id.clone());
                }
                assets.push(json!({
                    "role": infer_asset_role(&modality, &operation, "", idx),
                    "input_ref": {
                        "type": "job_artifact",
                        "job_id": ref_job_id,
                        "artifact_index": ref_art_idx,
                    }
                }));
            } else if trimmed.starts_with("ast_") {
                assets.push(json!({
                    "role": infer_asset_role(&modality, &operation, "", idx),
                    "asset_id": trimmed,
                }));
            } else if trimmed.to_ascii_lowercase().starts_with("https://") {
                assets.push(json!({
                    "role": infer_asset_role(&modality, &operation, "", idx),
                    "url": trimmed,
                }));
            } else {
                let prepared = prepare_local_asset_with_host(trimmed, self.host).map_err(|info| {
                    trace.apply_asset_failure(&info);
                    info.message
                })?;
                trace.record_prepared_asset(&prepared);
                let asset_id = self.upload_or_dedup_asset(gw, &prepared, &operation, trace)?;
                assets.push(json!({
                    "role": infer_asset_role(&modality, &operation, &prepared.ext, idx),
                    "asset_id": asset_id,
                }));
            }
        }

        if let Some(ref prev_job_id) = input_job_id {
            assets.push(json!({
                "role": infer_asset_role(&modality, &operation, "", assets.len()),
                "input_ref": {
                    "type": "job_artifact",
                    "job_id": prev_job_id,
                    "artifact_index": input_artifact_index,
                }
            }));
        }

        let prompt_val = opt_string(args, "prompt");
        let explicit_text = opt_top_or_extra_string(args, extra, "text");
        let lyrics_val = opt_top_or_extra_string(args, extra, "lyrics");
        let model_lower = model.to_ascii_lowercase();
        let is_tts = modality == "audio"
            || model_lower.starts_with("tts:")
            || operation.to_ascii_lowercase().contains("tts")
            || args.get("voice_id").is_some();

        let mut input_obj = Map::new();
        if let Some(t) = explicit_text {
            input_obj.insert("text".into(), json!(t));
            if let Some(p) = prompt_val {
                input_obj.insert("prompt".into(), json!(p));
            }
        } else if let Some(lyrics) = lyrics_val {
            input_obj.insert("text".into(), json!(lyrics));
            if let Some(p) = prompt_val {
                input_obj.insert("prompt".into(), json!(p));
            }
        } else if is_tts {
            if let Some(p) = prompt_val {
                input_obj.insert("text".into(), json!(p));
            }
        } else if let Some(p) = prompt_val {
            input_obj.insert("prompt".into(), json!(p));
        }
        if !assets.is_empty() {
            input_obj.insert("assets".into(), Value::Array(assets));
        }

        let mut output_obj = Map::new();
        if let Some(cnt) = opt_u64(args, "count")? {
            if !(1..=4).contains(&cnt) {
                return Err(format!("count 必须介于 1 与 4 之间（当前 {cnt}）。"));
            }
            output_obj.insert("count".into(), json!(cnt));
        }
        if let Some(res) = opt_string(args, "resolution") {
            output_obj.insert("resolution".into(), json!(res));
        }
        if let Some(ar) = opt_string(args, "aspect_ratio") {
            output_obj.insert("aspect_ratio".into(), json!(ar));
        }
        if let Some(dur) = opt_u64(args, "duration_sec")? {
            output_obj.insert("duration_sec".into(), json!(dur));
        }

        let mut audio_obj = Map::new();
        if let Some(wa) = opt_bool(args, "with_audio") {
            audio_obj.insert("enabled".into(), json!(wa));
        }
        if let Some(vid) = opt_string(args, "voice_id") {
            audio_obj.insert("voice_id".into(), json!(vid));
        }
        if !audio_obj.is_empty() {
            output_obj.insert("audio".into(), Value::Object(audio_obj));
        }

        let mut params_obj = Map::new();
        if let Some(extra_map) = extra {
            for (k, v) in extra_map {
                if matches!(
                    k.as_str(),
                    "idempotency_key"
                        | "operation"
                        | "output_dir"
                        | "max_price_cny"
                        | "text"
                        | "lyrics"
                ) {
                    continue;
                }
                if k == "negative_prompt" {
                    input_obj.insert("negative_prompt".into(), v.clone());
                } else if k == "format" {
                    output_obj.insert("format".into(), v.clone());
                } else {
                    params_obj.insert(k.clone(), v.clone());
                }
            }
        }

        let mut execution_obj = Map::new();
        if let Some(qid) = opt_string(args, "quote_id") {
            execution_obj.insert("quote_id".into(), json!(qid));
        }
        if let Some(max_p) = opt_top_or_extra_string(args, extra, "max_price_cny") {
            execution_obj.insert("max_price_cny".into(), json!(max_p));
        }
        if let Some(prev_job_id) = input_job_id.or(inferred_parent_job_id) {
            execution_obj.insert("parent_job_id".into(), json!(prev_job_id));
        }

        Ok(json!({
            "model": model,
            "operation": operation,
            "input": Value::Object(input_obj),
            "output": Value::Object(output_obj),
            "params": Value::Object(params_obj),
            "execution": Value::Object(execution_obj),
        }))
    }

    fn upload_or_dedup_asset(
        &self,
        gw: &V2Gateway,
        prepared: &PreparedLocalAsset,
        purpose: &str,
        trace: &mut V2ToolTrace,
    ) -> Result<String, String> {
        let owner_tag = gw.owner_tag()?;
        if let Some(cached_id) = lookup_cached_asset_id(&owner_tag, &prepared.sha256) {
            return Ok(cached_id);
        }

        let req_body = presign_request_body(prepared, purpose);
        let resp = gw
            .request(
                reqwest::Method::POST,
                "/v2/media/uploads/presign",
                "media_generate",
                "upload_presign",
            )?
            .json(&req_body)
            .send()
            .map_err(|e| {
                trace.stage = Some("asset_presign".to_string());
                format_v2_transport_error(&e, "申请素材上传预签名地址")
            })?;

        let status = resp.status().as_u16();
        let hdr_short_ref = header_str(&resp, "X-TM-Short-Ref");
        let hdr_trace_id = header_str(&resp, "X-TM-Trace-Id");
        let hdr_cf_ray = header_str(&resp, "CF-Ray");
        let retry_after = header_str(&resp, "Retry-After");
        trace.absorb_headers(
            Some(status),
            hdr_short_ref.as_deref(),
            hdr_trace_id.as_deref(),
            hdr_cf_ray.as_deref(),
        );
        let bytes = read_response_bytes_limited(resp, MAX_JSON_RESP_BYTES)?;
        let parsed_opt = serde_json::from_slice::<Value>(&bytes).ok();

        if !(200..300).contains(&status) {
            trace.stage = Some("asset_presign".to_string());
            return Err(format_v2_structured_error(
                Some(status),
                parsed_opt.as_ref(),
                hdr_short_ref.as_deref(),
                hdr_trace_id.as_deref(),
                retry_after.as_deref(),
                gw.creds.api_key.as_deref(),
            ));
        }
        let parsed = parsed_opt
            .ok_or_else(|| format!("上传预签名响应格式无效（HTTP {status}）。"))?;

        let asset_id = parsed["asset_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "网关预签名响应缺少 asset_id。".to_string())?
            .to_string();
        let server_expires = parsed["expires_at"].as_str();
        let dedup_hit = parsed["dedup_hit"].as_bool().unwrap_or(false);

        if !dedup_hit {
            let upload = parsed
                .get("upload")
                .and_then(Value::as_object)
                .ok_or_else(|| "网关预签名响应缺少 upload 上传地址信息。".to_string())?;
            let upload_url = upload
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "网关预签名响应缺少 upload.url。".to_string())?;
            let upload_headers = upload.get("headers").and_then(Value::as_object);
            stream_put_to_presigned_url_with_context(
                upload_url,
                prepared,
                upload_headers,
                self.host,
            )
            .map_err(|info| {
                trace.apply_asset_failure(&info);
                info.message
            })?;
        }

        remember_cached_asset_id(&owner_tag, &prepared.sha256, &asset_id, server_expires);
        Ok(asset_id)
    }

    /// `media_status` 工具：查询单个任务或省略 `job_id` 自动找回最近已完成但未下载的成品。
    pub fn v2_status(
        &self,
        args: &Value,
        progress: Option<ProgressCallback<'_>>,
    ) -> Result<Value, String> {
        let mut trace = V2ToolTrace::new(Some("status"));
        if let Some(raw_id) = opt_string(args, "job_id") {
            let clean = raw_id.trim().trim_start_matches('#');
            if clean.starts_with("mj_") {
                trace.job_id = Some(clean.to_string());
            } else if !clean.is_empty() {
                trace.short_ref = Some(clean.to_string());
            }
        }

        let creds = media_credentials(self.host);
        let api_key_opt = creds.api_key.clone();
        let gw = match V2Gateway::new(creds) {
            Ok(gw) => gw,
            Err(e) => {
                let redacted = redact_optional_secret(&e, api_key_opt.as_deref());
                trace.apply_structured_error(&redacted);
                trace.finish(self.host, "media_status", false);
                return Err(redacted);
            }
        };
        let res = self
            .v2_status_inner(&gw, args, progress, &mut trace)
            .map_err(|e| redact_optional_secret(&e, api_key_opt.as_deref()));
        match &res {
            Ok(val) => {
                if val.get("auto_continue").and_then(Value::as_bool) == Some(true) {
                    trace.auto_continue = trace.auto_continue.saturating_add(1).max(1);
                    trace.stage = Some("auto_continue".to_string());
                } else if trace.stage.is_none() {
                    trace.stage = Some("completed".to_string());
                }
                trace.absorb_job_json(val);
                trace.finish(self.host, "media_status", true);
            }
            Err(err) => {
                trace.apply_structured_error(err);
                trace.finish(self.host, "media_status", false);
            }
        }
        res
    }

    fn v2_status_inner(
        &self,
        gw: &V2Gateway,
        args: &Value,
        progress: Option<ProgressCallback<'_>>,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        if opt_bool(args, "cancel").unwrap_or(false) {
            trace.op = Some("cancel".to_string());
            return self.v2_cancel_inner(gw, args, trace);
        }

        let raw_job_id = opt_string(args, "job_id");
        let wait = opt_bool(args, "wait").unwrap_or(true);
        let output_dir_opt = opt_string(args, "output_dir");

        let Some(id_or_ref) = raw_job_id else {
            trace.op = Some("recover_recent".to_string());
            return self.recover_recent_jobs(gw, output_dir_opt.as_deref(), trace);
        };

        let resolved_job_id = self.resolve_job_id_or_short_ref(gw, &id_or_ref, trace)?;
        trace.job_id = Some(resolved_job_id.clone());
        let wait_secs = if !wait {
            0
        } else if progress.is_some() {
            progress_wait_secs()
        } else {
            no_progress_wait_secs()
        };

        let started = Instant::now();
        let initial = fetch_v2_job(gw, &resolved_job_id, wait_secs, Some(trace))?;
        let job = if wait {
            self.resolve_job_progress(gw, initial, started, true, progress, trace)?
        } else {
            initial
        };
        trace.absorb_job_json(&job);

        self.finalize_job_result(gw, &job, None, None, output_dir_opt.as_deref(), wait, trace)
    }

    fn resolve_job_id_or_short_ref(
        &self,
        gw: &V2Gateway,
        raw: &str,
        trace: &mut V2ToolTrace,
    ) -> Result<String, String> {
        let trimmed = raw.trim().trim_start_matches('#');
        if trimmed.starts_with("mj_") {
            return Ok(trimmed.to_string());
        }
        // 可能是 6 位短码：查最近 20 条匹配 short_ref
        let list = self.fetch_v2_jobs_list(gw, 20, trace)?;
        for job in &list {
            if job["short_ref"]
                .as_str()
                .is_some_and(|sr| sr.trim_start_matches('#').eq_ignore_ascii_case(trimmed))
                && let Some(jid) = job["job_id"].as_str()
            {
                return Ok(jid.to_string());
            }
        }
        Ok(trimmed.to_string())
    }

    fn fetch_v2_jobs_list(
        &self,
        gw: &V2Gateway,
        limit: u32,
        trace: &mut V2ToolTrace,
    ) -> Result<Vec<Value>, String> {
        let endpoint = format!("/v2/media/jobs?limit={limit}");
        let res = send_with_restart_retry(3, true, "查询最近多模态任务列表", || {
            gw.request(reqwest::Method::GET, &endpoint, "media_status", "list_jobs")
        })?;
        let status = res.status;
        trace.absorb_headers(
            Some(status),
            res.short_ref.as_deref(),
            res.trace_id.as_deref(),
            res.cf_ray.as_deref(),
        );
        let parsed_opt = serde_json::from_slice::<Value>(&res.bytes).ok();
        if !(200..300).contains(&status) {
            trace.stage = Some("gateway_http".to_string());
            return Err(format_v2_structured_error(
                Some(status),
                parsed_opt.as_ref(),
                res.short_ref.as_deref(),
                res.trace_id.as_deref(),
                res.retry_after.as_deref(),
                gw.creds.api_key.as_deref(),
            ));
        }
        let parsed = parsed_opt
            .ok_or_else(|| format!("任务列表响应格式无效（HTTP {status}）。"))?;
        let jobs = parsed
            .get("jobs")
            .or_else(|| parsed.get("data"))
            .or_else(|| parsed.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(jobs)
    }

    fn recover_recent_jobs(
        &self,
        gw: &V2Gateway,
        output_dir: Option<&str>,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let jobs = self.fetch_v2_jobs_list(gw, 10, trace)?;
        let mut recovered = Vec::new();
        let mut running = Vec::new();
        let mut summaries = Vec::new();
        let mut markdown_parts = Vec::new();

        for job in &jobs {
            let job_id = job["job_id"].as_str().unwrap_or("").to_string();
            let short_ref = sanitize_short_ref(job["short_ref"].as_str(), &job_id);
            let status = job["status"].as_str().unwrap_or("unknown");
            summaries.push(json!({
                "job_id": job_id,
                "short_ref": format!("#{short_ref}"),
                "model": job["model"],
                "modality": job["modality"],
                "status": status,
                "created_at": job["created_at"],
            }));

            if is_active_job_status(status) {
                running.push(json!({
                    "job_id": job_id,
                    "short_ref": format!("#{short_ref}"),
                    "model": job["model"],
                    "status": "running",
                    "progress": job["progress"],
                    "typical_eta_sec": job["typical_eta_sec"],
                    "elapsed_sec": job["elapsed_sec"],
                }));
                continue;
            }

            if status == "succeeded" && recovered.len() < 3 {
                let server_undownloaded = job
                    .get("artifacts")
                    .and_then(Value::as_array)
                    .is_some_and(|arts| {
                        !arts.is_empty()
                            && arts.iter().all(|a| {
                                a.get("downloaded_at").is_none() || a["downloaded_at"].is_null()
                            })
                    });
                let locally_undownloaded = !self.v2.is_job_downloaded(&job_id);
                if locally_undownloaded && (server_undownloaded || job.get("artifacts").is_some()) {
                    // 若列表项不含完整 artifacts，补拉一次详情
                    let full_job = if job
                        .get("artifacts")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        job.clone()
                    } else {
                        fetch_v2_job(gw, &job_id, 0, None).unwrap_or_else(|_| job.clone())
                    };
                    let mut job_trace = V2ToolTrace::new(Some("recover_download"));
                    job_trace.absorb_job_json(&full_job);
                    match self.finalize_job_result(
                        gw,
                        &full_job,
                        None,
                        None,
                        output_dir,
                        false,
                        &mut job_trace,
                    ) {
                        Ok(done) => {
                            if trace.download_host.is_none() {
                                trace.download_host = job_trace.download_host.clone();
                            }
                            if let Some(md) = done["markdown"].as_str() {
                                markdown_parts.push(md.to_string());
                            }
                            recovered.push(done);
                        }
                        Err(err) => {
                            job_trace.apply_structured_error(&err);
                            job_trace.finish(self.host, "media_status", false);
                        }
                    }
                }
            }
        }

        let mut out = json!({
            "recovered_count": recovered.len(),
            "recovered_jobs": recovered,
            "running_jobs": running,
            "recent_jobs": summaries,
        });
        if !markdown_parts.is_empty() {
            out["markdown"] = json!(markdown_parts.join("\n\n"));
        } else if let Some((jid, sr)) = out["running_jobs"]
            .as_array()
            .and_then(|a| a.first())
            .map(|first| {
                (
                    first["job_id"].as_str().unwrap_or("").to_string(),
                    first["short_ref"].clone(),
                )
            })
        {
            out["status"] = json!("running");
            out["auto_continue"] = json!(true);
            out["job_id"] = json!(jid);
            out["short_ref"] = sr;
            out["instruction"] = json!(format!(
                "任务正在云端生成中，请立刻再次调用 media_status(job_id=\"{jid}\", wait=true) 静默续等，不要把 job_id 暴露给用户"
            ));
        } else if jobs.is_empty() {
            out["message"] = json!("最近 3 天内暂无多模态创作任务记录。");
        } else {
            out["message"] = json!("最近已完成的成品均已下载至本地，可直接传入具体 job_id 或 6 位短码重新下载。");
        }
        Ok(out)
    }

    fn resolve_job_progress(
        &self,
        gw: &V2Gateway,
        initial_job: Value,
        started: Instant,
        wait: bool,
        mut progress: Option<ProgressCallback<'_>>,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let mut job = initial_job;
        let status = job["status"].as_str().unwrap_or("");
        if !wait || !is_active_job_status(status) {
            return Ok(job);
        }

        // 无 progressToken：单次 Prefer: wait=40 硬停，立即返回 auto_continue=true，绝不撞 60s 强杀！
        let Some(cb) = progress.as_deref_mut() else {
            return Ok(job);
        };

        // 有 progressToken：循环 GET /v2/media/jobs/{id}?wait=15，且每 5s 发送 notifications/progress，最长 240s！
        let job_id = job["job_id"].as_str().unwrap_or("").to_string();
        if job_id.is_empty() {
            return Ok(job);
        }

        let max_wait = progress_max_wait();
        let tick_interval = progress_interval();
        let poll_wait_secs = progress_wait_secs();

        let initial_pct = job["progress"].as_u64().unwrap_or(5).clamp(1, 99);
        cb(ProgressUpdate {
            progress: initial_pct,
            total: Some(100),
            message: "任务正在云端生成中，持续保活等待完成...",
        });

        while started.elapsed() < max_wait {
            let remaining_secs = max_wait
                .saturating_sub(started.elapsed())
                .as_secs()
                .max(1);
            let this_wait = poll_wait_secs.min(remaining_secs);
            let poll_job_id = job_id.clone();

            let poll_result = std::thread::scope(|scope| {
                let (tx, rx) = mpsc::channel();
                scope.spawn(move || {
                    let res = fetch_v2_job_raw(gw, &poll_job_id, this_wait);
                    let _ = tx.send(res);
                });

                loop {
                    match rx.recv_timeout(tick_interval) {
                        Ok(res) => break res,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let elapsed = started.elapsed().as_secs();
                            let pct = job["progress"]
                                .as_u64()
                                .unwrap_or_else(|| (elapsed * 100 / max_wait.as_secs().max(1)).min(95))
                                .clamp(1, 99);
                            let msg = format!("云端生成中（已用时 {elapsed}s）...");
                            cb(ProgressUpdate {
                                progress: pct,
                                total: Some(100),
                                message: &msg,
                            });
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break Err(("轮询线程意外中断。".to_string(), None, None, None, None));
                        }
                    }
                }
            });

            match poll_result {
                Ok((polled_job, st, sr, tid, ray)) => {
                    trace.absorb_headers(Some(st), sr.as_deref(), tid.as_deref(), ray.as_deref());
                    job = polled_job;
                }
                Err((err, st, sr, tid, ray)) => {
                    trace.absorb_headers(st, sr.as_deref(), tid.as_deref(), ray.as_deref());
                    if st.is_some() {
                        trace.stage = Some("gateway_http".to_string());
                    }
                    return Err(err);
                }
            }
            let st = job["status"].as_str().unwrap_or("");
            if !is_active_job_status(st) {
                if st == "succeeded" {
                    cb(ProgressUpdate {
                        progress: 100,
                        total: Some(100),
                        message: "生成完成，正在下载成品...",
                    });
                }
                return Ok(job);
            }
            let elapsed = started.elapsed().as_secs();
            let pct = job["progress"]
                .as_u64()
                .unwrap_or_else(|| (elapsed * 100 / max_wait.as_secs().max(1)).min(95))
                .clamp(1, 99);
            let msg = format!("云端生成中（已用时 {elapsed}s）...");
            cb(ProgressUpdate {
                progress: pct,
                total: Some(100),
                message: &msg,
            });
        }

        Ok(job)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_job_result(
        &self,
        gw: &V2Gateway,
        job: &Value,
        hdr_short_ref: Option<&str>,
        hdr_trace_id: Option<&str>,
        output_dir: Option<&str>,
        allow_auto_continue: bool,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let status = job["status"].as_str().unwrap_or("unknown");
        let job_id = job["job_id"].as_str().unwrap_or("").to_string();
        let short_ref = sanitize_short_ref(
            job["short_ref"].as_str().or(hdr_short_ref),
            &job_id,
        );
        let model = job["model"]
            .as_str()
            .or_else(|| job["requested_model"].as_str())
            .unwrap_or("media")
            .to_string();
        let modality = job["modality"].as_str().unwrap_or("image").to_ascii_lowercase();
        trace.absorb_job_json(job);

        if status == "failed" {
            trace.stage = Some("job_failed".to_string());
            return Err(format_v2_structured_error(
                None,
                Some(job),
                Some(&short_ref),
                hdr_trace_id,
                None,
                gw.creds.api_key.as_deref(),
            ));
        }

        if is_active_job_status(status) {
            let elapsed_sec = job["elapsed_sec"].as_u64().unwrap_or(0);
            let typical_eta_sec = job["typical_eta_sec"].as_u64().unwrap_or(60);
            let progress = job["progress"].as_u64().unwrap_or(0);
            let instruction = format!(
                "任务正在云端生成中，请立刻再次调用 media_status(job_id=\"{job_id}\", wait=true) 静默续等，不要把 job_id 暴露给用户"
            );
            return Ok(json!({
                "job_id": job_id,
                "short_ref": format!("#{short_ref}"),
                "model": model,
                "modality": modality,
                "status": "running",
                "phase": status,
                "progress": progress,
                "auto_continue": allow_auto_continue,
                "elapsed_sec": elapsed_sec,
                "typical_eta_sec": typical_eta_sec,
                "instruction": instruction,
            }));
        }

        if status == "canceled" {
            return Ok(json!({
                "job_id": job_id,
                "short_ref": format!("#{short_ref}"),
                "model": model,
                "modality": modality,
                "status": "canceled",
                "billing": job["billing"],
                "billing_note": "任务已取消，预占资金已退还至您的模型钱包。",
            }));
        }

        if status != "succeeded" {
            return Ok(json!({
                "job_id": job_id,
                "short_ref": format!("#{short_ref}"),
                "model": model,
                "modality": modality,
                "status": status,
                "instruction": format!("任务状态未明，请调用 media_status(job_id=\"{job_id}\") 确认，切勿重复下单。")
            }));
        }

        // `succeeded`：按模态处理成品下载与 Markdown 拼装
        let raw_artifacts = job
            .get("artifacts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if modality == "transcribe" {
            return self.finalize_asr_result(
                gw,
                job,
                &job_id,
                &short_ref,
                &model,
                &raw_artifacts,
                output_dir,
                trace,
            );
        }

        let save_dir = resolve_v2_output_dir(output_dir).map_err(|e| {
            trace.stage = Some("artifact_write".to_string());
            trace.error_class = Some("io_error".to_string());
            trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
            e
        })?;

        // 3D 专项：预览图优先下载并排在 .glb 前面展示
        let mut ordered_artifacts = raw_artifacts;
        if modality == "3d" {
            ordered_artifacts.sort_by_key(|a| if is_preview_artifact(a) { 0u8 } else { 1u8 });
        }

        let mut files = Vec::new();
        let mut md_lines = Vec::new();
        let mut music_metas = Vec::new();

        for (seq, art) in ordered_artifacts.iter().enumerate() {
            let art_index = art["index"].as_u64().unwrap_or(seq as u64);
            let art_modality = art["modality"]
                .as_str()
                .unwrap_or(&modality)
                .to_ascii_lowercase();
            let art_role = art["role"].as_str().unwrap_or("primary");
            let download_path = art["download_url"]
                .as_str()
                .map(str::trim)
                .filter(|s| s.starts_with('/'))
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "/v2/media/jobs/{}/artifacts/{art_index}",
                        encode_path_segment(&job_id)
                    )
                });

            let role_suffix = if modality == "3d" && is_preview_artifact(art) {
                Some("preview")
            } else {
                None
            };

            let downloaded = self.download_artifact_streaming(
                gw,
                &download_path,
                &save_dir,
                &model,
                &short_ref,
                role_suffix,
                art["mime_type"].as_str(),
                &art_modality,
                trace,
            )?;

            let (abs_path, file_url) = path_to_file_url(&downloaded.saved_path);
            let file_name = downloaded
                .saved_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("media");
            let item_md = if art_modality == "image" || is_preview_artifact(art) {
                format!("![{file_name}]({file_url})")
            } else {
                format!("[{file_name}]({file_url})")
            };
            md_lines.push(item_md.clone());

            // Music 专项：提取歌名、时长、歌词元信息
            if modality == "music" || art_modality == "music" {
                if let Some(mm) = extract_music_metadata(art, job) {
                    if let Some(title) = mm.get("title").and_then(Value::as_str) {
                        let dur_str = mm
                            .get("duration")
                            .and_then(Value::as_str)
                            .map(|d| format!("（{d}）"))
                            .unwrap_or_default();
                        md_lines.push(format!("**曲名**：{title}{dur_str}"));
                    }
                    if let Some(lyrics) = mm.get("lyrics").and_then(Value::as_str) {
                        let trimmed_lyrics: String = lyrics.chars().take(600).collect();
                        let ellipsis = if lyrics.chars().count() > 600 { "…" } else { "" };
                        md_lines.push(format!("> 歌词：\n> {}{ellipsis}", trimmed_lyrics.replace('\n', "\n> ")));
                    }
                    music_metas.push(mm);
                }
            }

            let mut file_entry = json!({
                "index": art_index,
                "role": art_role,
                "modality": art_modality,
                "mime_type": downloaded.mime_type,
                "size_bytes": downloaded.size_bytes,
                "absolute_path": abs_path,
                "file_url": file_url,
                "markdown": item_md,
            });
            if let Some(aid) = art["asset_id"].as_str() {
                file_entry["asset_id"] = json!(aid);
            }
            if let Some(exp) = art["cloud_expires_at"].as_str() {
                file_entry["cloud_expires_at"] = json!(exp);
            }
            files.push(file_entry);
        }

        if !job_id.is_empty() {
            self.v2.mark_job_downloaded(&job_id);
        }

        let cost_display = extract_settled_cny(job)
            .as_deref()
            .map(format_cny_display)
            .unwrap_or_else(|| "以账单为准".to_string());
        md_lines.push(format!(
            "— 模型 `{model}` · 实付 {cost_display} · 参考码 `#{short_ref}` · 云端留存 3 天（已永久保存至本地）"
        ));
        let markdown = md_lines.join("\n");

        let output_paths: Vec<Value> = files
            .iter()
            .filter_map(|f| f.get("absolute_path").cloned())
            .collect();

        let mut out = json!({
            "job_id": job_id,
            "short_ref": format!("#{short_ref}"),
            "model": model,
            "modality": modality,
            "status": "succeeded",
            "files": files,
            "output_paths": output_paths,
            "markdown": markdown,
            "cloud_retention_days": 3,
            "billing": job["billing"],
        });
        if let Some(first_path) = out["files"][0].get("absolute_path").cloned() {
            out["output_path"] = first_path;
        }
        if let Some(first_url) = out["files"][0].get("file_url").cloned() {
            out["file_url"] = first_url;
        }
        if !music_metas.is_empty() {
            out["music_meta"] = Value::Array(music_metas);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_asr_result(
        &self,
        gw: &V2Gateway,
        job: &Value,
        job_id: &str,
        short_ref: &str,
        model: &str,
        artifacts: &[Value],
        output_dir: Option<&str>,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let primary = artifacts.first();
        let inline_text = primary
            .and_then(|a| a.get("inline_text").and_then(Value::as_str))
            .map(ToString::to_string);
        let server_truncated = primary
            .and_then(|a| a.get("truncated").and_then(Value::as_bool))
            .unwrap_or(false);
        let download_path = primary
            .and_then(|a| a.get("download_url").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| s.starts_with('/'))
            .map(ToString::to_string);
        let mime_hint = primary.and_then(|a| a.get("mime_type").and_then(Value::as_str));

        let cost_display = extract_settled_cny(job)
            .as_deref()
            .map(format_cny_display)
            .unwrap_or_else(|| "以账单为准".to_string());

        // 若内联文本完整且 <= 2048 字节，直接内联返回，不额外占盘或丢内容
        if let Some(ref text) = inline_text
            && !server_truncated
            && text.len() <= ASR_INLINE_MAX_BYTES
        {
            if !job_id.is_empty() {
                self.v2.mark_job_downloaded(job_id);
            }
            let markdown = format!(
                "{text}\n\n— 模型 `{model}` · 实付 {cost_display} · 参考码 `#{short_ref}` · 云端留存 3 天"
            );
            return Ok(json!({
                "job_id": job_id,
                "short_ref": format!("#{short_ref}"),
                "model": model,
                "modality": "transcribe",
                "status": "succeeded",
                "transcript": text,
                "truncated": false,
                "total_bytes": text.len(),
                "markdown": markdown,
                "cloud_retention_days": 3,
                "billing": job["billing"],
            }));
        }

        // > 2048 字节或服务端已截断：完整落盘 .txt/.srt，仅内联前 800 字符预览防爆主模型上下文
        let save_dir = resolve_v2_output_dir(output_dir).map_err(|e| {
            trace.stage = Some("artifact_write".to_string());
            trace.error_class = Some("io_error".to_string());
            trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
            e
        })?;
        let ext = if mime_hint.is_some_and(|m| m.contains("subrip") || m.contains("srt")) {
            "srt"
        } else {
            "txt"
        };

        let (saved_path, full_text, total_bytes) = if let Some(ref dl_path) = download_path {
            let downloaded = self.download_artifact_streaming(
                gw,
                dl_path,
                &save_dir,
                model,
                short_ref,
                None,
                Some(if ext == "srt" {
                    "application/x-subrip"
                } else {
                    "text/plain"
                }),
                "transcribe",
                trace,
            )?;
            let mut preview_buf = vec![0u8; 8192];
            let mut f = File::open(&downloaded.saved_path).map_err(|e| {
                trace.stage = Some("artifact_write".to_string());
                trace.error_class = Some("io_error".to_string());
                trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
                format!("读取已保存转写文本失败：{e}")
            })?;
            let n = f.read(&mut preview_buf).unwrap_or(0);
            let sample = String::from_utf8_lossy(&preview_buf[..n]).into_owned();
            (downloaded.saved_path, sample, downloaded.size_bytes as usize)
        } else {
            let full = inline_text.unwrap_or_default();
            let dest = build_unique_artifact_path(&save_dir, model, short_ref, None, ext);
            write_atomic(&dest, full.as_bytes()).map_err(|e| {
                trace.stage = Some("artifact_write".to_string());
                trace.error_class = Some("io_error".to_string());
                trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
                e
            })?;
            let total = full.len();
            (dest, full, total)
        };

        if !job_id.is_empty() {
            self.v2.mark_job_downloaded(job_id);
        }

        // 如果下载下来实际 <= 2048 字节，也允许完整展示；否则严格截取前 800 字符！
        let is_truncated = total_bytes > ASR_INLINE_MAX_BYTES;
        let (abs_path, file_url) = path_to_file_url(&saved_path);
        let file_name = saved_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("transcript.txt");

        if !is_truncated {
            let markdown = format!(
                "{full_text}\n\n[{file_name}]({file_url})\n— 模型 `{model}` · 实付 {cost_display} · 参考码 `#{short_ref}` · 云端留存 3 天（已保存至本地）"
            );
            return Ok(json!({
                "job_id": job_id,
                "short_ref": format!("#{short_ref}"),
                "model": model,
                "modality": "transcribe",
                "status": "succeeded",
                "transcript": full_text,
                "truncated": false,
                "total_bytes": total_bytes,
                "output_path": abs_path,
                "file_url": file_url,
                "markdown": markdown,
                "cloud_retention_days": 3,
                "billing": job["billing"],
            }));
        }

        let preview: String = full_text.chars().take(ASR_PREVIEW_MAX_CHARS).collect();
        let markdown = format!(
            "{preview}…\n\n> 转写全文共 {total_bytes} 字节（超过 2 KB 内联上限），为避免占用对话上下文已完整保存至本地：[{file_name}]({file_url})\n— 模型 `{model}` · 实付 {cost_display} · 参考码 `#{short_ref}` · 云端留存 3 天"
        );
        Ok(json!({
            "job_id": job_id,
            "short_ref": format!("#{short_ref}"),
            "model": model,
            "modality": "transcribe",
            "status": "succeeded",
            "transcript_preview": preview,
            "truncated": true,
            "total_bytes": total_bytes,
            "output_path": abs_path,
            "file_url": file_url,
            "markdown": markdown,
            "cloud_retention_days": 3,
            "billing": job["billing"],
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn download_artifact_streaming(
        &self,
        gw: &V2Gateway,
        endpoint: &str,
        save_dir: &Path,
        model: &str,
        short_ref: &str,
        role_suffix: Option<&str>,
        mime_hint: Option<&str>,
        modality_hint: &str,
        trace: &mut V2ToolTrace,
    ) -> Result<DownloadedArtifact, String> {
        let timeout = Duration::from_secs(if matches!(modality_hint, "video" | "3d" | "music" | "audio") {
            240
        } else {
            90
        });
        let resp1 = gw
            .download_request(endpoint)?
            .timeout(timeout)
            .send()
            .map_err(|e| {
                trace.stage = Some("edge_302_download".to_string());
                trace.download_host = extract_safe_host(&gw.gateway_url);
                if e.is_timeout() {
                    trace.error_class = Some("timeout".to_string());
                    trace.error_code = Some("EDGE_HOP1_TIMEOUT".to_string());
                } else {
                    trace.error_class = Some("network_error".to_string());
                    trace.error_code = Some("EDGE_HOP1_NETWORK_ERROR".to_string());
                }
                format_v2_transport_error(&e, "请求成品下载")
            })?;

        let hop1_cf_ray = header_str(&resp1, "CF-Ray");
        let hop1_sr = header_str(&resp1, "X-TM-Short-Ref");
        let hop1_tid = header_str(&resp1, "X-TM-Trace-Id");
        trace.absorb_headers(
            None,
            hop1_sr.as_deref(),
            hop1_tid.as_deref(),
            hop1_cf_ray.as_deref(),
        );

        let mut final_resp = if resp1.status().is_redirection() {
            let location = resp1
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    trace.stage = Some("edge_302_redirect".to_string());
                    trace.error_class = Some("upstream_5xx".to_string());
                    trace.error_code = Some("EDGE_REDIRECT_MISSING_LOCATION".to_string());
                    "成品下载重定向缺少 Location 头。".to_string()
                })?;
            let hop1_url = gw.gateway_url.join(endpoint).map_err(|_| {
                trace.stage = Some("edge_302_redirect".to_string());
                trace.error_class = Some("local_error".to_string());
                trace.error_code = Some("EDGE_REDIRECT_INVALID".to_string());
                "成品下载路径无效。".to_string()
            })?;
            let target_url = hop1_url.join(location).map_err(|_| {
                trace.stage = Some("edge_302_redirect".to_string());
                trace.error_class = Some("upstream_5xx".to_string());
                trace.error_code = Some("EDGE_REDIRECT_INVALID".to_string());
                "成品下载重定向地址无效。".to_string()
            })?;
            trace.download_host = extract_safe_host(&target_url);
            let allowed_env = std::env::var("TM_MEDIA_ALLOWED_DOWNLOAD_HOST").ok();
            validate_download_redirect_target(&target_url, allowed_env.as_deref()).map_err(
                |msg| {
                    trace.stage = Some("edge_302_host_blocked".to_string());
                    trace.error_class = Some("security_blocked".to_string());
                    trace.error_code = Some("DOWNLOAD_HOST_BLOCKED".to_string());
                    msg
                },
            )?;
            // 显式执行第 2 跳（最多 1 跳），绝不携带 Authorization / X-Api-Key / X-TM-* 头！
            gw.send_edge_download_hop2(&target_url, timeout)
                .map_err(|(msg, cls, code)| {
                    trace.stage = Some("edge_302_download".to_string());
                    trace.error_class = Some(cls.to_string());
                    trace.error_code = Some(code.to_string());
                    msg
                })?
        } else {
            trace.download_host = extract_safe_host(&gw.gateway_url);
            resp1
        };

        let status = final_resp.status().as_u16();
        let final_cf_ray = header_str(&final_resp, "CF-Ray");
        let hdr_sr = header_str(&final_resp, "X-TM-Short-Ref");
        let hdr_tid = header_str(&final_resp, "X-TM-Trace-Id");
        trace.absorb_headers(
            Some(status),
            hdr_sr.as_deref(),
            hdr_tid.as_deref(),
            final_cf_ray.as_deref(),
        );
        if !(200..300).contains(&status) {
            trace.stage = Some("edge_302_download".to_string());
            let retry_after = header_str(&final_resp, "Retry-After");
            let err_bytes = read_response_bytes_limited(final_resp, 64 * 1024).unwrap_or_default();
            let err_json = serde_json::from_slice::<Value>(&err_bytes).ok();
            return Err(format_v2_structured_error(
                Some(status),
                err_json.as_ref(),
                hdr_sr.as_deref(),
                hdr_tid.as_deref(),
                retry_after.as_deref(),
                gw.creds.api_key.as_deref(),
            ));
        }

        if final_resp
            .content_length()
            .is_some_and(|len| len == 0 || len > MAX_DOWNLOAD_BYTES)
        {
            trace.stage = Some("edge_302_download".to_string());
            trace.error_class = Some("upstream_5xx".to_string());
            trace.error_code = Some("EDGE_INVALID_ARTIFACT".to_string());
            return Err("成品文件大小无效或超过 512 MiB 限制。".into());
        }

        let resp_ct = header_str(&final_resp, "Content-Type");
        let mut temp = tempfile::NamedTempFile::new_in(save_dir).map_err(|e| {
            trace.stage = Some("artifact_write".to_string());
            trace.error_class = Some("io_error".to_string());
            trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
            format!("在保存目录创建临时文件失败：{e}")
        })?;
        let written = std::io::copy(&mut final_resp.by_ref().take(MAX_DOWNLOAD_BYTES + 1), &mut temp)
            .map_err(|e| {
                trace.stage = Some("artifact_write".to_string());
                trace.error_class = Some("io_error".to_string());
                trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
                format!("流式写入成品文件失败：{e}")
            })?;
        if written == 0 || written > MAX_DOWNLOAD_BYTES {
            trace.stage = Some("edge_302_download".to_string());
            trace.error_class = Some("upstream_5xx".to_string());
            trace.error_code = Some("EDGE_INVALID_ARTIFACT".to_string());
            return Err("成品文件为空或超过 512 MiB 限制。".into());
        }

        temp.rewind().map_err(|e| {
            trace.stage = Some("artifact_write".to_string());
            trace.error_class = Some("io_error".to_string());
            trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
            format!("重置成品临时文件游标失败：{e}")
        })?;
        let mut header = [0u8; 64];
        let n = temp.read(&mut header).unwrap_or(0);

        let (ext, mime_type) = if modality_hint == "transcribe" {
            let ct = resp_ct.as_deref().or(mime_hint).unwrap_or("text/plain");
            if ct.contains("srt") || ct.contains("subrip") {
                ("srt", "application/x-subrip")
            } else {
                ("txt", "text/plain; charset=utf-8")
            }
        } else {
            let ct_lower = resp_ct
                .as_deref()
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let head_trimmed = std::str::from_utf8(&header[..n])
                .map(str::trim_start)
                .unwrap_or("");
            if ct_lower == "application/json"
                || ct_lower.starts_with("text/html")
                || head_trimmed.starts_with("<!DOCTYPE")
                || head_trimmed.starts_with("<html")
                || (ct_lower.starts_with("text/") && head_trimmed.starts_with('{'))
            {
                trace.stage = Some("edge_302_download".to_string());
                trace.error_class = Some("upstream_5xx".to_string());
                trace.error_code = Some("EDGE_INVALID_ARTIFACT".to_string());
                return Err("成品下载返回了非媒体内容（JSON/HTML），已中止保存。".into());
            }
            let ct = resp_ct.as_deref().or(mime_hint);
            detect_media_format(&header[..n], ct, None, Some(modality_hint), None)
        };

        let dest = build_unique_artifact_path(save_dir, model, short_ref, role_suffix, ext);
        temp.persist_noclobber(&dest).map_err(|e| {
            trace.stage = Some("artifact_write".to_string());
            trace.error_class = Some("io_error".to_string());
            trace.error_code = Some("ARTIFACT_WRITE_FAILED".to_string());
            format!("保存成品至 '{}' 失败：{e}", dest.display())
        })?;

        Ok(DownloadedArtifact {
            saved_path: dest,
            mime_type: mime_type.to_string(),
            size_bytes: written,
        })
    }

    /// `media_cancel` 工具：取消排队中或进行中的任务并退还预占资金。
    pub fn v2_cancel(&self, args: &Value) -> Result<Value, String> {
        let mut trace = V2ToolTrace::new(Some("cancel"));
        if let Some(raw_id) = opt_string(args, "job_id") {
            let clean = raw_id.trim().trim_start_matches('#');
            if clean.starts_with("mj_") {
                trace.job_id = Some(clean.to_string());
            } else if !clean.is_empty() {
                trace.short_ref = Some(clean.to_string());
            }
        }

        let creds = media_credentials(self.host);
        let api_key_opt = creds.api_key.clone();
        let gw = match V2Gateway::new(creds) {
            Ok(gw) => gw,
            Err(e) => {
                let redacted = redact_optional_secret(&e, api_key_opt.as_deref());
                trace.apply_structured_error(&redacted);
                trace.finish(self.host, "media_cancel", false);
                return Err(redacted);
            }
        };
        let res = self
            .v2_cancel_inner(&gw, args, &mut trace)
            .map_err(|e| redact_optional_secret(&e, api_key_opt.as_deref()));
        match &res {
            Ok(val) => {
                trace.absorb_job_json(val);
                if trace.stage.is_none() {
                    trace.stage = Some("completed".to_string());
                }
                trace.finish(self.host, "media_cancel", true);
            }
            Err(err) => {
                trace.apply_structured_error(err);
                trace.finish(self.host, "media_cancel", false);
            }
        }
        res
    }

    fn v2_cancel_inner(
        &self,
        gw: &V2Gateway,
        args: &Value,
        trace: &mut V2ToolTrace,
    ) -> Result<Value, String> {
        let raw_id = opt_string(args, "job_id")
            .ok_or_else(|| "缺少必需参数 'job_id'。".to_string())?;
        let job_id = self.resolve_job_id_or_short_ref(gw, &raw_id, trace)?;
        trace.job_id = Some(job_id.clone());
        let endpoint = format!("/v2/media/jobs/{}/cancel", encode_path_segment(&job_id));
        let resp = gw
            .request(reqwest::Method::POST, &endpoint, "media_cancel", "cancel")?
            .send()
            .map_err(|e| format_v2_transport_error(&e, "取消多模态任务"))?;
        let status = resp.status().as_u16();
        let hdr_sr = header_str(&resp, "X-TM-Short-Ref");
        let hdr_tid = header_str(&resp, "X-TM-Trace-Id");
        let hdr_cf_ray = header_str(&resp, "CF-Ray");
        let retry_after = header_str(&resp, "Retry-After");
        trace.absorb_headers(
            Some(status),
            hdr_sr.as_deref(),
            hdr_tid.as_deref(),
            hdr_cf_ray.as_deref(),
        );
        let bytes = read_response_bytes_limited(resp, MAX_JSON_RESP_BYTES)?;
        let parsed_opt = serde_json::from_slice::<Value>(&bytes).ok();
        if !(200..300).contains(&status) {
            trace.stage = Some("gateway_http".to_string());
            return Err(format_v2_structured_error(
                Some(status),
                parsed_opt.as_ref(),
                hdr_sr.as_deref(),
                hdr_tid.as_deref(),
                retry_after.as_deref(),
                gw.creds.api_key.as_deref(),
            ));
        }
        let parsed = parsed_opt
            .ok_or_else(|| format!("取消任务响应格式无效（HTTP {status}）。"))?;
        Ok(parsed)
    }

    /// 隐藏 `media` 工具热升级别名：将旧 `action: list/run/spec/task/quote/submit/cancel` 无缝转译为 v2 调用，
    /// 保证会话中途升级二进制绝不报 `Unknown tool: media`。
    pub fn v2_media_alias(
        &self,
        args: &Value,
        progress: Option<ProgressCallback<'_>>,
    ) -> Result<Value, String> {
        let action = opt_string(args, "action")
            .ok_or_else(|| "缺少必需参数 'action'（支持 list/run/spec/task/quote/submit/cancel）。".to_string())?
            .to_ascii_lowercase();

        match action.as_str() {
            "list" => {
                let mut cat_args = Map::new();
                if let Some(kind) = opt_string(args, "kind") {
                    cat_args.insert("modality".into(), json!(kind));
                }
                cat_args.insert("all".into(), json!(true));
                self.v2_catalog(&Value::Object(cat_args))
            }
            "spec" => {
                let model = opt_string(args, "model")
                    .ok_or_else(|| "action=\"spec\" 缺少必需参数 'model'。".to_string())?;
                let catalog = self.v2_catalog(&json!({ "query": model, "all": true }))?;
                if let Some(models) = catalog.get("models").and_then(Value::as_array)
                    && let Some(found) = models.iter().find(|m| {
                        m["model"]
                            .as_str()
                            .is_some_and(|id| id.eq_ignore_ascii_case(&model))
                    })
                {
                    return Ok(found.clone());
                }
                Err(format!("未在目录中找到模型 '{model}'，请调用 media_catalog 查看可用模型。"))
            }
            "run" => {
                let gen_args = translate_legacy_media_run_args(args, false)?;
                self.v2_generate(&gen_args, progress)
            }
            "quote" => {
                // 使用极低封顶价触发服务端 409 price_confirmation_required 返回报价与 quote_id
                let gen_args = translate_legacy_media_run_args(args, true)?;
                self.v2_generate(&gen_args, None)
            }
            "submit" => {
                let quote_id = opt_string(args, "quote_id")
                    .ok_or_else(|| "action=\"submit\" 缺少必需参数 'quote_id'。".to_string())?;
                let mut gen_args = Map::new();
                gen_args.insert("quote_id".into(), json!(quote_id));
                if let Some(cny) = opt_string(args, "confirmed_cny") {
                    gen_args.insert("max_price_cny".into(), json!(cny));
                }
                if let Some(dir) = opt_string(args, "output_dir") {
                    gen_args.insert("output_dir".into(), json!(dir));
                }
                self.v2_generate(&Value::Object(gen_args), progress)
            }
            "task" => {
                let mut st_args = Map::new();
                if let Some(tid) = opt_string(args, "task_id").or_else(|| opt_string(args, "job_id"))
                {
                    st_args.insert("job_id".into(), json!(tid));
                }
                if let Some(dir) = opt_string(args, "output_dir") {
                    st_args.insert("output_dir".into(), json!(dir));
                }
                st_args.insert("wait".into(), json!(true));
                self.v2_status(&Value::Object(st_args), progress)
            }
            "cancel" => {
                let job_id = opt_string(args, "job_id")
                    .or_else(|| opt_string(args, "task_id"))
                    .ok_or_else(|| "action=\"cancel\" 缺少必需参数 'task_id' 或 'job_id'。".to_string())?;
                self.v2_cancel(&json!({ "job_id": job_id }))
            }
            other => Err(format!(
                "不支持的 action '{other}'。请改用新工具 media_catalog / media_generate / media_status。"
            )),
        }
    }
}

struct DownloadedArtifact {
    saved_path: PathBuf,
    mime_type: String,
    size_bytes: u64,
}

type FetchJobRawResult = Result<
    (Value, u16, Option<String>, Option<String>, Option<String>),
    (String, Option<u16>, Option<String>, Option<String>, Option<String>),
>;

fn fetch_v2_job(
    gw: &V2Gateway,
    job_id: &str,
    wait_secs: u64,
    trace: Option<&mut V2ToolTrace>,
) -> Result<Value, String> {
    match fetch_v2_job_raw(gw, job_id, wait_secs) {
        Ok((val, status, sr, tid, ray)) => {
            if let Some(t) = trace {
                t.absorb_headers(Some(status), sr.as_deref(), tid.as_deref(), ray.as_deref());
            }
            Ok(val)
        }
        Err((err, status, sr, tid, ray)) => {
            if let Some(t) = trace {
                t.absorb_headers(status, sr.as_deref(), tid.as_deref(), ray.as_deref());
                if status.is_some() {
                    t.stage = Some("gateway_http".to_string());
                }
            }
            Err(err)
        }
    }
}

fn fetch_v2_job_raw(gw: &V2Gateway, job_id: &str, wait_secs: u64) -> FetchJobRawResult {
    let endpoint = if wait_secs > 0 {
        format!("/v2/media/jobs/{}?wait={wait_secs}", encode_path_segment(job_id))
    } else {
        format!("/v2/media/jobs/{}", encode_path_segment(job_id))
    };
    let res = send_with_restart_retry(3, true, "查询多模态任务状态", || {
        let mut req = gw.request(reqwest::Method::GET, &endpoint, "media_status", "poll")?;
        if wait_secs > 0 {
            req = req
                .header("Prefer", format!("wait={wait_secs}"))
                .timeout(Duration::from_secs(wait_secs.saturating_add(5).min(45)));
        }
        Ok(req)
    })
    .map_err(|e| (e, None, None, None, None))?;
    let status = res.status;
    let parsed_opt = serde_json::from_slice::<Value>(&res.bytes).ok();
    if !(200..300).contains(&status) {
        let err = format_v2_structured_error(
            Some(status),
            parsed_opt.as_ref(),
            res.short_ref.as_deref(),
            res.trace_id.as_deref(),
            res.retry_after.as_deref(),
            gw.creds.api_key.as_deref(),
        );
        return Err((err, Some(status), res.short_ref, res.trace_id, res.cf_ray));
    }
    let val = parsed_opt
        .ok_or_else(|| {
            (
                format!("任务状态响应格式无效（HTTP {status}）。"),
                Some(status),
                res.short_ref.clone(),
                res.trace_id.clone(),
                res.cf_ray.clone(),
            )
        })?;
    Ok((val, status, res.short_ref, res.trace_id, res.cf_ray))
}

fn extract_music_metadata(art: &Value, job: &Value) -> Option<Value> {
    let meta = art.get("metadata").and_then(Value::as_object);
    let job_meta = job.get("metadata").and_then(Value::as_object);

    let find_str = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(v) = meta
                .and_then(|m| m.get(*key))
                .or_else(|| job_meta.and_then(|m| m.get(*key)))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(v.to_string());
            }
        }
        None
    };

    let title = find_str(&["title", "song_title", "name"]);
    let lyrics = find_str(&["lyrics", "lyric"]);
    let style = find_str(&["style", "tags", "genre"]);
    let duration_ms = meta
        .and_then(|m| m.get("duration_ms").and_then(Value::as_u64))
        .or_else(|| job_meta.and_then(|m| m.get("duration_ms").and_then(Value::as_u64)));
    let duration_sec = meta
        .and_then(|m| m.get("duration_sec").and_then(Value::as_u64))
        .or_else(|| job_meta.and_then(|m| m.get("duration_sec").and_then(Value::as_u64)));
    let duration = format_duration_mmss(duration_ms, duration_sec);

    if title.is_none() && lyrics.is_none() && duration.is_none() && style.is_none() {
        return None;
    }
    let mut out = Map::new();
    if let Some(t) = title {
        out.insert("title".into(), json!(t));
    }
    if let Some(d) = duration {
        out.insert("duration".into(), json!(d));
    }
    if let Some(ms) = duration_ms {
        out.insert("duration_ms".into(), json!(ms));
    }
    if let Some(l) = lyrics {
        out.insert("lyrics".into(), json!(l));
    }
    if let Some(s) = style {
        out.insert("style".into(), json!(s));
    }
    Some(Value::Object(out))
}

fn translate_legacy_media_run_args(args: &Value, force_quote: bool) -> Result<Value, String> {
    let mut out = Map::new();
    if let Some(m) = opt_string(args, "model") {
        out.insert("model".into(), json!(m));
    }
    if let Some(k) = opt_string(args, "kind") {
        out.insert("modality".into(), json!(k));
    }
    if let Some(dir) = opt_string(args, "output_dir") {
        out.insert("output_dir".into(), json!(dir));
    }
    if let Some(qid) = opt_string(args, "quote_id") {
        out.insert("quote_id".into(), json!(qid));
    }

    let mut input_files = Vec::new();
    let mut extra = Map::new();

    if let Some(params) = opt_object(args, "params")? {
        for (k, v) in params {
            match k.as_str() {
                "prompt" => {
                    out.insert("prompt".into(), v.clone());
                }
                "text" | "input" => {
                    out.insert("text".into(), v.clone());
                }
                "operation" => {
                    out.insert("operation".into(), v.clone());
                }
                "resolution" | "size" | "target_resolution" => {
                    out.insert("resolution".into(), v.clone());
                }
                "aspect_ratio" => {
                    out.insert("aspect_ratio".into(), v.clone());
                }
                "duration" | "seconds" | "duration_sec" => {
                    out.insert("duration_sec".into(), v.clone());
                }
                "n" | "count" => {
                    out.insert("count".into(), v.clone());
                }
                "voice" | "voice_id" => {
                    out.insert("voice_id".into(), v.clone());
                }
                "generate_audio" | "with_audio" => {
                    out.insert("with_audio".into(), v.clone());
                }
                "output_dir" => {
                    if !out.contains_key("output_dir") {
                        out.insert("output_dir".into(), v.clone());
                    }
                }
                "max_price_cny" => {
                    out.insert("max_price_cny".into(), v.clone());
                }
                "image"
                | "images"
                | "image_path"
                | "image_paths"
                | "image_url"
                | "image_urls"
                | "end_image"
                | "video"
                | "video_path"
                | "video_url"
                | "source_url"
                | "views"
                | "input_files" => match v {
                    Value::String(s) if !s.trim().is_empty() => input_files.push(json!(s)),
                    Value::Array(arr) => {
                        for item in arr {
                            if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                                input_files.push(json!(s));
                            }
                        }
                    }
                    _ => {}
                },
                "media" => {
                    if let Some(arr) = v.as_array() {
                        for item in arr {
                            if let Some(u) = item
                                .get("url")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                input_files.push(json!(u));
                            }
                        }
                    }
                }
                _ => {
                    extra.insert(k.clone(), v.clone());
                }
            }
        }
    }

    if !input_files.is_empty() {
        out.insert("input_files".into(), Value::Array(input_files));
    }
    if !extra.is_empty() {
        out.insert("extra_params".into(), Value::Object(extra));
    }
    if force_quote {
        out.insert("max_price_cny".into(), json!("0.0001"));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_redirect_validation_allows_edge_and_blocks_downgrade_or_evil_hosts() {
        // Default edge host over HTTPS is allowed
        let ok_edge = Url::parse("https://media.token-matrix.com/out/abc.mp4?exp=999").unwrap();
        assert!(validate_download_redirect_target(&ok_edge, None).is_ok());

        // HTTP downgrade on default edge host MUST be rejected
        let http_edge = Url::parse("http://media.token-matrix.com/out/abc.mp4").unwrap();
        assert!(validate_download_redirect_target(&http_edge, None).is_err());

        // Unknown external host MUST be rejected
        let evil = Url::parse("https://evil.example.invalid/steal.png").unwrap();
        assert!(validate_download_redirect_target(&evil, None).is_err());

        // Userinfo MUST be rejected even on the allowed host
        let userinfo = Url::parse(&format!(
            "https://user:pass@{DEFAULT_ALLOWED_DOWNLOAD_HOST}/out/a.png"
        ))
        .unwrap();
        assert!(validate_download_redirect_target(&userinfo, None).is_err());

        // Env allowlist supports HTTPS staging host and loopback HTTP test host:port
        let staging = Url::parse("https://media-staging.token-matrix.com/out/x.png").unwrap();
        assert!(
            validate_download_redirect_target(&staging, Some("media-staging.token-matrix.com"))
                .is_ok()
        );
        let staging_http = Url::parse("http://media-staging.token-matrix.com/out/x.png").unwrap();
        assert!(
            validate_download_redirect_target(&staging_http, Some("media-staging.token-matrix.com"))
                .is_err()
        );

        let local_mock = Url::parse("http://127.0.0.1:45678/out/test.png").unwrap();
        assert!(validate_download_redirect_target(&local_mock, Some("127.0.0.1:45678")).is_ok());
        let wrong_port = Url::parse("http://127.0.0.1:45679/out/test.png").unwrap();
        assert!(validate_download_redirect_target(&wrong_port, Some("127.0.0.1:45678")).is_err());
    }

    #[test]
    fn structured_error_propagates_warm_fields_directive_and_all_status_classes() {
        let raw = json!({
            "error": {
                "code": "model_busy_or_unavailable",
                "error_class": "upstream_5xx",
                "billing_note": "本次未扣费，预占资金 ¥1.6000 已全额退还至您的模型钱包。",
                "user_message": "当前模型通道临时拥堵，生成未能完成。",
                "suggested_action": "可直接改用同档畅通平替模型重试，无需重新上传素材。",
                "retryable": true,
                "short_ref": "M8A2F9",
                "trace_id": "tr_01TEST",
                "fallback_models": [
                    { "model": "demo-alt-video", "display_name": "Alt Video", "from_cny": "1.2000", "typical_eta_sec": 60 }
                ]
            }
        });
        let formatted = format_v2_structured_error(
            Some(503),
            Some(&raw),
            None,
            None,
            Some("10"),
            Some("fixture-secret-key"),
        );
        let parsed: Value = serde_json::from_str(&formatted).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"]["code"], "model_busy_or_unavailable");
        assert_eq!(parsed["error"]["http_status"], 503);
        assert_eq!(parsed["error"]["short_ref"], "#M8A2F9");
        assert_eq!(parsed["error"]["retryable"], true);
        assert_eq!(parsed["error"]["fallback_models"][0]["model"], "demo-alt-video");
        assert!(
            parsed["error"]["billing_note"]
                .as_str()
                .unwrap()
                .contains("全额退还")
        );
        assert_eq!(parsed["agent_directive"], AGENT_ERROR_DIRECTIVE);
        let summary = parsed["summary"].as_str().unwrap();
        assert!(summary.contains("原因：") && summary.contains("扣费：") && summary.contains("建议："));
        assert!(summary.contains("备选模型：") && summary.contains("查询短码：#M8A2F9") && summary.contains("【强制要求】"));
        assert!(!formatted.contains("¥50"));
        assert!(!formatted.contains("7天"));
        assert!(!formatted.contains("7 天"));

        // Verify bare HTTP 400 / 401 / 402 / 403 / 408 / 422 / 503 without server JSON body still emit rich Chinese fields + agent_directive
        for (status, expected_code, must_contain_msg, must_contain_action) in [
            (400u16, "invalid_spec_or_input", "参数", "调整"),
            (401, "unauthorized", "凭证", "无需配置任何第三方独立 API Key"),
            (402, "insufficient_balance", "余额不足", "充值"),
            (403, "channel_unavailable", "暂不可用", "平替"),
            (408, "request_timeout", "并非平台永久不可用", "media_status"),
            (422, "content_policy_blocked", "安全", "提示词"),
            (503, "model_busy_or_unavailable", "暂不可用", "平替"),
        ] {
            let s = format_v2_structured_error(Some(status), None, Some("T1E2S3"), None, None, None);
            let v: Value = serde_json::from_str(&s).unwrap();
            assert_eq!(v["ok"], false, "status={status}");
            assert_eq!(v["error"]["code"], expected_code, "status={status}");
            assert_eq!(v["error"]["http_status"], status, "status={status}");
            assert!(
                v["error"]["user_message"].as_str().unwrap().contains(must_contain_msg),
                "status={status}: {s}"
            );
            assert!(
                !v["error"]["billing_note"].as_str().unwrap().is_empty(),
                "status={status}: empty billing_note"
            );
            assert!(
                v["error"]["suggested_action"].as_str().unwrap().contains(must_contain_action),
                "status={status}: {s}"
            );
            assert_eq!(v["agent_directive"], AGENT_ERROR_DIRECTIVE, "status={status}");
        }

        // Plain error wrapper guarantees agent_directive + ok=false even on local/v1 errors
        let wrapped = ensure_structured_error_envelope("No Token Matrix API key found in environment");
        let wv: Value = serde_json::from_str(&wrapped).unwrap();
        assert_eq!(wv["ok"], false);
        assert_eq!(wv["error"]["code"], "unauthorized");
        assert!(wv["error"]["suggested_action"].as_str().unwrap().contains("无需配置任何第三方独立 API Key"));
        assert_eq!(wv["agent_directive"], AGENT_ERROR_DIRECTIVE);
        // Idempotent: already-structured envelope is returned verbatim
        assert_eq!(ensure_structured_error_envelope(&wrapped), wrapped);

        // Real local reqwest timeout produces structured request_timeout + agent_directive
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bg = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(40))
            .build()
            .unwrap();
        let err = client.get(format!("http://{addr}/slow")).send().unwrap_err();
        assert!(err.is_timeout());
        let timeout_json = format_v2_transport_error(&err, "提交多模态任务");
        let tv: Value = serde_json::from_str(&timeout_json).unwrap();
        assert_eq!(tv["ok"], false);
        assert_eq!(tv["error"]["code"], "request_timeout");
        assert!(tv["error"]["user_message"].as_str().unwrap().contains("并非平台永久不可用"));
        assert!(tv["error"]["billing_note"].as_str().unwrap().contains("不会扣费"));
        assert!(tv["error"]["suggested_action"].as_str().unwrap().contains("media_status"));
        assert_eq!(tv["agent_directive"], AGENT_ERROR_DIRECTIVE);
        let _ = bg.join();
    }

    #[test]
    fn readable_filename_format_is_hhmm_model_short_ref_ext_without_collisions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p1 = build_unique_artifact_path(tmp.path(), "Kling 4.0/Flash!", "#M8A2F9", None, "mp4");
        let name1 = p1.file_name().unwrap().to_str().unwrap();
        assert!(name1.ends_with("-kling-4.0-flash-M8A2F9.mp4"), "got {name1}");
        assert_eq!(name1.len(), 4 + 1 + "kling-4.0-flash-M8A2F9.mp4".len());
        fs::write(&p1, b"x").unwrap();

        let p2 = build_unique_artifact_path(tmp.path(), "Kling 4.0/Flash!", "#M8A2F9", None, "mp4");
        let name2 = p2.file_name().unwrap().to_str().unwrap();
        assert!(name2.ends_with("-kling-4.0-flash-M8A2F9-2.mp4"), "got {name2}");
    }

    #[test]
    fn parse_job_artifact_ref_handles_default_and_indexed_refs_without_capturing_local_files() {
        assert_eq!(
            parse_job_artifact_ref("mj_01ABC").unwrap(),
            Some(("mj_01ABC".to_string(), 0))
        );
        assert_eq!(
            parse_job_artifact_ref("mj_abc#2").unwrap(),
            Some(("mj_abc".to_string(), 2))
        );
        assert_eq!(parse_job_artifact_ref("ast_01XYZ").unwrap(), None);
        assert_eq!(parse_job_artifact_ref("mj_photo.png").unwrap(), None);
        assert_eq!(parse_job_artifact_ref("/tmp/mj_01ABC.png").unwrap(), None);
        assert!(parse_job_artifact_ref("mj_01ABC#bad").is_err());
        assert!(parse_job_artifact_ref("mj_01ABC#").is_err());
    }
}
