use crate::auth::{self, EmailLoginRequest, LoginErrorPayload};
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::models;
use crate::repair::decode_base64_bounded;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 1000;
const MAX_CATEGORIES: usize = 5;
const MAX_APP_VERSION_UTF16: usize = 64;
const MAX_HOST_ARCH_UTF16: usize = 32;
const MAX_PLATFORM_UTF16: usize = 64;
const MAX_MODEL_UTF16: usize = 256;
const MAX_TASK_PHASE_UTF16: usize = 32;
const MAX_TASK_STATUS_UTF16: usize = 32;
const MAX_TASK_MESSAGE_UTF16: usize = 1024;
const MAX_IMAGE_NAME_UTF16: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT_WITH_IMAGES: Duration = Duration::from_secs(30);

/// 与服务端 `POST /v1/feedback`（`install_feedback.go`）严格对齐的图片附件上限。
pub const MAX_FEEDBACK_IMAGES: usize = 5;
pub const MAX_FEEDBACK_IMAGE_BYTES: usize = 1024 * 1024;
pub const MAX_FEEDBACK_TOTAL_IMAGE_BYTES: usize = 4 * 1024 * 1024;

/// 与网关 `POST /v1/feedback`（`install_feedback.go`）严格对齐的分类白名单
pub const ALLOWED_CATEGORIES: &[&str] = &[
    "密钥与权限",
    "平台识别",
    "下载与安装",
    "客户端连接",
    "其他",
];

/// 与 `server/feedback-api.md` 完全一致的阶段枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FeedbackStage {
    Catalog,
    Configuration,
    Preparing,
    Installing,
    Ready,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackImageAttachment {
    #[serde(default)]
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFeedbackImage {
    pub name: String,
    pub mime_type: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackRequest {
    pub platform: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub images: Vec<FeedbackImageAttachment>,
    // 只允许 Rust 内部的自动报告及测试设置，不接受 WebView 提供的凭据覆盖。
    #[serde(skip_deserializing)]
    pub api_key_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackReceipt {
    pub id: String,
}

pub fn effective_feedback_endpoint() -> String {
    format!("{}/v1/feedback", models::effective_gateway_root())
}

fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn is_valid_category(s: &str) -> bool {
    ALLOWED_CATEGORIES.contains(&s)
}

/// 按 UTF-16 码元上限安全截断字符串，满足服务端 `utf16.Encode` 字段限长校验。
fn truncate_utf16(input: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in input.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

fn format_task_for_gateway(task: &crate::diagnostics::DoctorTaskRecord, active_key: &str) -> Value {
    let phase = truncate_utf16(task.stage.trim(), MAX_TASK_PHASE_UTF16);
    let status = truncate_utf16(task.outcome.trim(), MAX_TASK_STATUS_UTF16);
    let err_part = Diagnostics::redact(task.deterministic_error.trim(), Some(active_key));
    let summary_part = Diagnostics::redact(task.summary.trim(), Some(active_key));
    let raw_msg = if summary_part.is_empty() {
        format!("[{}] {}", task.component, err_part)
    } else if err_part.is_empty() || summary_part.contains(&err_part) {
        format!("[{}] {}", task.component, summary_part)
    } else {
        format!("[{}] {} | {}", task.component, err_part, summary_part)
    };
    let message = truncate_utf16(raw_msg.trim(), MAX_TASK_MESSAGE_UTF16);
    json!({
        "phase": if phase.is_empty() { "unknown".to_owned() } else { phase },
        "status": if status.is_empty() { "failed".to_owned() } else { status },
        "message": message,
    })
}

fn is_valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(idx, b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn normalize_image_mime(mime: &str) -> Result<(&'static str, &'static str), String> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Ok(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Ok(("image/jpeg", "jpg")),
        "image/webp" => Ok(("image/webp", "webp")),
        other => Err(format!(
            "不支持的截图格式 `{other}`，仅支持 PNG / JPEG / WebP"
        )),
    }
}

fn sniff_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'])
    {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn sanitize_image_filename(raw: &str, index: usize, ext: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '"' | '\\' | ';' => '_',
            other => other,
        })
        .collect();
    let cleaned = truncate_utf16(cleaned.trim(), MAX_IMAGE_NAME_UTF16);
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("screenshot-{index}.{ext}")
    } else {
        cleaned
    }
}

/// 校验并解码反馈附带截图（最多 5 张，PNG/JPEG/WebP 真实魔数匹配，单张 ≤ 1 MiB，总图 ≤ 4 MiB），
/// 严格保持用户排列顺序，供二进制 multipart 传输避免 Base64 33% 带宽膨胀。
pub fn validate_and_decode_feedback_images(
    images: &[FeedbackImageAttachment],
) -> Result<Vec<DecodedFeedbackImage>, String> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    if images.len() > MAX_FEEDBACK_IMAGES {
        return Err(format!(
            "最多只能附带 {MAX_FEEDBACK_IMAGES} 张截图，请删除部分截图后再试"
        ));
    }

    let mut total_bytes = 0usize;
    let mut decoded = Vec::with_capacity(images.len());

    for (idx, img) in images.iter().enumerate() {
        let (canonical_mime, ext) = normalize_image_mime(&img.mime_type)?;
        let bytes = decode_base64_bounded(&img.data_base64, MAX_FEEDBACK_IMAGE_BYTES)?;
        let sniffed = sniff_image_magic(&bytes)
            .ok_or_else(|| format!("第 {} 张截图内容损坏或不是有效的 PNG/JPEG/WebP 图片", idx + 1))?;
        if sniffed != canonical_mime {
            return Err(format!(
                "第 {} 张截图格式与文件内容不一致（声明 {}，实际 {}）",
                idx + 1,
                canonical_mime,
                sniffed
            ));
        }

        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_FEEDBACK_TOTAL_IMAGE_BYTES {
            return Err(format!(
                "附带截图总大小超出 {} MiB 上限，请删减部分截图后重试",
                MAX_FEEDBACK_TOTAL_IMAGE_BYTES / (1024 * 1024)
            ));
        }

        decoded.push(DecodedFeedbackImage {
            name: sanitize_image_filename(&img.name, idx + 1, ext),
            mime_type: canonical_mime,
            bytes,
        });
    }

    Ok(decoded)
}

fn generate_multipart_boundary(report_json: &[u8], images: &[DecodedFeedbackImage]) -> String {
    let mut nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    loop {
        let mut hasher = Sha256::new();
        hasher.update(report_json);
        hasher.update(nonce.to_le_bytes());
        for img in images {
            hasher.update(img.bytes.len().to_le_bytes());
            if let Some(prefix) = img.bytes.get(..img.bytes.len().min(64)) {
                hasher.update(prefix);
            }
        }
        let digest = hasher.finalize();
        let mut boundary = String::from("----TokenMatrixFeedback");
        for b in &digest[..12] {
            use std::fmt::Write as _;
            let _ = write!(&mut boundary, "{b:02x}");
        }
        let needle = boundary.as_bytes();
        let collides = report_json.windows(needle.len()).any(|w| w == needle)
            || images
                .iter()
                .any(|img| img.bytes.windows(needle.len()).any(|w| w == needle));
        if !collides {
            return boundary;
        }
        nonce = nonce.wrapping_add(1);
    }
}

/// 以零额外依赖构造标准 RFC 7578 `multipart/form-data` 二进制包体，
/// 一次预分配总容量，避免多图拷贝与 Base64 33% 传输膨胀。
pub fn build_feedback_multipart_body(
    report_json: &[u8],
    images: &[DecodedFeedbackImage],
) -> (String, Vec<u8>) {
    let boundary = generate_multipart_boundary(report_json, images);
    let est_size = report_json.len()
        + images
            .iter()
            .map(|img| img.bytes.len() + img.name.len() + 160)
            .sum::<usize>()
        + 256;

    let mut body = Vec::with_capacity(est_size);
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(
        b"\r\nContent-Disposition: form-data; name=\"report\"\r\nContent-Type: application/json\r\n\r\n",
    );
    body.extend_from_slice(report_json);
    body.extend_from_slice(b"\r\n");

    for img in images {
        body.extend_from_slice(b"--");
        body.extend_from_slice(boundary.as_bytes());
        body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"images\"; filename=\"");
        body.extend_from_slice(img.name.as_bytes());
        body.extend_from_slice(b"\"\r\nContent-Type: ");
        body.extend_from_slice(img.mime_type.as_bytes());
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(&img.bytes);
        body.extend_from_slice(b"\r\n");
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");

    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// 构建符合 `server/feedback-api.md` 契约的脱敏反馈 JSON 包体并校验 256 KiB 体积限制。
pub fn build_feedback_payload(
    req: &FeedbackRequest,
    stage: FeedbackStage,
    elapsed_seconds: Option<u64>,
    active_key: &str,
    log: &Diagnostics,
) -> Result<Value, String> {
    if req.description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!("问题描述不能超过 {MAX_DESCRIPTION_CHARS} 个字符"));
    }

    let requested_platform = req
        .platform
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(p) = requested_platform {
        if !is_valid_slug(p) {
            return Err("无效的目标组件标识".into());
        }
    }

    let mut categories = Vec::new();
    for raw_cat in &req.categories {
        let cat = raw_cat.trim();
        if cat.is_empty() {
            continue;
        }
        if !is_valid_category(cat) {
            return Err(format!("无效的问题分类标识: {cat}"));
        }
        if !categories.iter().any(|existing| existing == cat) {
            categories.push(cat.to_owned());
        }
        if categories.len() >= MAX_CATEGORIES {
            break;
        }
    }

    let (resolved_platform, family, doctor_model, client_model, last_task) =
        log.resolve_feedback_context(requested_platform);

    let safe_platform = resolved_platform
        .filter(|p| is_valid_slug(p))
        .map(|p| truncate_utf16(&p, MAX_PLATFORM_UTF16));
    let safe_family = family.filter(|f| f.encode_utf16().count() <= 64);
    let safe_doctor_model = doctor_model.map(|m| truncate_utf16(&m, MAX_MODEL_UTF16));
    let safe_client_model = client_model.map(|m| truncate_utf16(&m, MAX_MODEL_UTF16));
    let safe_task = last_task
        .as_ref()
        .map(|t| format_task_for_gateway(t, active_key));
    let safe_description = Diagnostics::redact(req.description.trim(), Some(active_key));
    let safe_logs = log.report_logs(Some(active_key));

    let payload = json!({
        "schemaVersion": 1,
        "appVersion": truncate_utf16(env!("CARGO_PKG_VERSION"), MAX_APP_VERSION_UTF16),
        "host": {
            "os": std::env::consts::OS,
            "arch": truncate_utf16(std::env::consts::ARCH, MAX_HOST_ARCH_UTF16),
        },
        "platform": safe_platform,
        "family": safe_family,
        "stage": stage,
        "elapsedSeconds": elapsed_seconds,
        "task": safe_task,
        "piModel": safe_doctor_model,
        "clientModel": safe_client_model,
        "categories": categories,
        "description": safe_description,
        "logs": safe_logs,
    });

    let encoded = serde_json::to_vec(&payload)
        .map_err(|e| format!("序列化诊断反馈失败: {e}"))?;
    if encoded.len() > MAX_PAYLOAD_BYTES {
        return Err("诊断反馈包体超出 256 KiB 限制，请精简补充说明后重试".into());
    }

    Ok(payload)
}

/// 提交问题反馈到 `POST /v1/feedback` 并校验 36 位 UUID 回执。
/// 无截图时走原 `application/json` 通道；附带截图时走二进制 `multipart/form-data` 省去 Base64 膨胀。
pub async fn submit_feedback(
    req: FeedbackRequest,
    stage: FeedbackStage,
    elapsed_seconds: Option<u64>,
    log: &Diagnostics,
) -> Result<FeedbackReceipt, String> {
    let raw_key = match req
        .api_key_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(override_key) => credential::validate_api_key(override_key)?,
        None => credential::load_api_key()?
            .ok_or_else(|| "提交问题反馈需要先登录 Token Matrix 账号".to_string())?,
    };

    send_feedback(&req, stage, elapsed_seconds, &raw_key, log, &effective_feedback_endpoint()).await
}

/// 登录页始终重新认证。不能读取其他会话的凭据或附带上一账号的诊断日志。
pub(crate) async fn submit_login_feedback(
    login: &EmailLoginRequest,
    mut req: FeedbackRequest,
    site_root: &str,
    endpoint: &str,
) -> Result<FeedbackReceipt, LoginErrorPayload> {
    let key = auth::feedback_key(login, site_root).await?;
    req.description = Diagnostics::redact(&req.description, Some(&login.password));
    if let Some(code) = login.totp_code.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        req.description = Diagnostics::redact(&req.description, Some(code));
    }
    let log = Diagnostics::in_memory();
    log.record("登录页提交反馈，安装仍受额度限制", None);
    send_feedback(&req, FeedbackStage::Catalog, None, &key, &log, endpoint)
        .await
        .map_err(|e| LoginErrorPayload::new("FEEDBACK_FAILED", e))
}

async fn send_feedback(
    req: &FeedbackRequest,
    stage: FeedbackStage,
    elapsed_seconds: Option<u64>,
    raw_key: &str,
    log: &Diagnostics,
    endpoint: &str,
) -> Result<FeedbackReceipt, String> {
    let payload = build_feedback_payload(req, stage, elapsed_seconds, raw_key, log)?;
    let decoded_images = validate_and_decode_feedback_images(&req.images)?;

    let is_loopback = reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "127.0.0.1" | "localhost" | "::1" | "[::1]"))
        })
        .unwrap_or(false);

    let timeout = if decoded_images.is_empty() {
        REQUEST_TIMEOUT
    } else {
        REQUEST_TIMEOUT_WITH_IMAGES
    };

    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout);
    if is_loopback {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| format!("初始化反馈客户端失败: {e}"))?;

    let image_count = decoded_images.len();
    let receipt = if decoded_images.is_empty() {
        post_feedback_payload(&client, endpoint, raw_key, &payload).await?
    } else {
        post_feedback_multipart(&client, endpoint, raw_key, &payload, &decoded_images).await?
    };

    let detail = if image_count > 0 {
        format!(
            "诊断反馈已提交（含 {image_count} 张截图），回执单号: {}",
            receipt.id
        )
    } else {
        format!("诊断反馈已提交，回执单号: {}", receipt.id)
    };
    log.write_stage("INFO", "feedback.sent", detail, Some(raw_key));
    Ok(receipt)
}

async fn read_feedback_response(
    mut resp: reqwest::Response,
    has_images: bool,
) -> Result<FeedbackReceipt, String> {
    match resp.status().as_u16() {
        201 => {}
        400 => {
            return Err(
                "诊断反馈格式校验未通过（HTTP 400），请升级安装助手或精简内容后重试".into(),
            );
        }
        401 | 403 => {
            return Err("当前账号登录状态已失效，请重新登录后再试".into());
        }
        413 => {
            if has_images {
                return Err(
                    "附带截图体积超出服务端限制（HTTP 413），请删减截图后重试".into(),
                );
            }
            return Err("诊断反馈包体超出服务端 256 KiB 限制，请精简补充说明后重试".into());
        }
        415 => {
            if has_images {
                return Err(
                    "当前反馈服务端暂未开启截图上传支持（HTTP 415），请先移除截图再提交".into(),
                );
            }
            return Err("反馈服务暂不支持当前请求格式（HTTP 415）".into());
        }
        429 => {
            return Err("反馈提交过于频繁，请稍候片刻再试".into());
        }
        503 => {
            return Err("反馈服务当前较忙，请稍候片刻再试".into());
        }
        code => {
            return Err(format!("反馈服务暂时不可用（HTTP {code}），请稍后重试"));
        }
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| "读取反馈回执失败，请检查网络连接".to_string())?
    {
        if bytes.len().saturating_add(chunk.len()) > 2048 {
            return Err("反馈服务返回了超出预期大小的回执".into());
        }
        bytes.extend_from_slice(&chunk);
    }

    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "反馈服务返回的回执格式无效".to_string())?;
    let id = doc
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| is_valid_uuid(id))
        .ok_or_else(|| "反馈服务未返回有效的回执单号".to_string())?;

    Ok(FeedbackReceipt { id: id.to_owned() })
}

pub async fn post_feedback_payload(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    payload: &Value,
) -> Result<FeedbackReceipt, String> {
    let resp = client
        .post(endpoint)
        .bearer_auth(api_key)
        .json(payload)
        .send()
        .await
        .map_err(|e| {
            let redacted = Diagnostics::redact(&e.to_string(), Some(api_key));
            format!("无法连接 Token Matrix 反馈服务: {redacted}")
        })?;

    read_feedback_response(resp, false).await
}

pub async fn post_feedback_multipart(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    payload: &Value,
    images: &[DecodedFeedbackImage],
) -> Result<FeedbackReceipt, String> {
    let report_json =
        serde_json::to_vec(payload).map_err(|e| format!("序列化诊断反馈失败: {e}"))?;
    let (content_type, body) = build_feedback_multipart_body(&report_json, images);

    let resp = client
        .post(endpoint)
        .bearer_auth(api_key)
        .header(reqwest::header::CONTENT_TYPE, content_type)
        .body(body)
        .send()
        .await
        .map_err(|e| {
            let redacted = Diagnostics::redact(&e.to_string(), Some(api_key));
            format!("无法连接 Token Matrix 反馈服务: {redacted}")
        })?;

    read_feedback_response(resp, true).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DoctorTaskRecord;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn b64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn sample_png(tag: u8) -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0, 0, 0, 13, b'I', b'H', b'D', b'R', tag]
    }

    fn sample_jpeg(tag: u8) -> Vec<u8> {
        vec![0xff, 0xd8, 0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', tag, 0xff, 0xd9]
    }

    fn sample_webp(tag: u8) -> Vec<u8> {
        vec![b'R', b'I', b'F', b'F', 16, 0, 0, 0, b'W', b'E', b'B', b'P', b'V', b'P', b'8', b' ', tag]
    }

    #[tokio::test]
    async fn builds_redacted_doctor_feedback_and_verifies_uuid_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Diagnostics::with_app_data(tmp.path());
        let secret = "sk-tm-feedback-secret-889900";

        log.record_component_models(
            "orca",
            Some("gpt"),
            Some("gpt-5.2-codex"),
            Some("gpt-5.2-codex"),
            Some(secret),
        );
        log.record_task_summary(
            DoctorTaskRecord {
                component: "orca".into(),
                stage: "upgrade_desktop".into(),
                deterministic_error: format!("NSIS 退出码 1 ({secret})"),
                doctor_triggered: true,
                doctor_engine: Some("codex".into()),
                engine_source: Some("installed_standard".into()),
                trigger_code: None,
                post_verify_passed: Some(false),
                doctor_model: Some("gpt-5.2-codex".into()),
                outcome: "failed".into(),
                rounds: 1,
                exit_code: Some(2),
                elapsed_ms: 9150,
                summary: format!("stderr: installer locked, token={secret}"),
            },
            Some(secret),
        );

        let req = FeedbackRequest {
            platform: None,
            categories: vec!["下载与安装".into(), "客户端连接".into(), "下载与安装".into()],
            description: format!("升级 Orca 时报错，我的密钥是 {secret}"),
            images: Vec::new(),
            api_key_override: None,
        };
        let payload =
            build_feedback_payload(&req, FeedbackStage::Failed, Some(37), secret, &log).unwrap();
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(serialized.len() <= MAX_PAYLOAD_BYTES);
        assert!(!serialized.contains(secret));
        assert_eq!(payload["schemaVersion"], 1);
        assert_eq!(payload["platform"], "orca");
        assert_eq!(payload["family"], "gpt");
        assert_eq!(payload["stage"], "failed");
        assert_eq!(payload["elapsedSeconds"], 37);
        assert_eq!(payload["piModel"], "gpt-5.2-codex");
        assert_eq!(payload["categories"], json!(["下载与安装", "客户端连接"]));
        // 严格对齐服务端 install_feedback.go 的 task 契约：{ phase, status, message }
        assert_eq!(payload["task"]["phase"], "upgrade_desktop");
        assert_eq!(payload["task"]["status"], "failed");
        let task_msg = payload["task"]["message"].as_str().unwrap();
        assert!(task_msg.contains("NSIS 退出码 1"));
        assert!(!task_msg.contains(secret));
        assert!(task_msg.encode_utf16().count() <= MAX_TASK_MESSAGE_UTF16);

        let client = Client::builder().no_proxy().build().unwrap();
        let expected_uuid = "f46ebee7-9be9-49b2-bd70-f92807ac1b5f";

        for (status, body, ok_id) in [
            (
                "201 Created",
                json!({ "id": expected_uuid }).to_string(),
                Some(expected_uuid),
            ),
            ("201 Created", "{}".to_string(), None),
            ("400 Bad Request", "{}".to_string(), None),
            ("401 Unauthorized", "{}".to_string(), None),
            ("429 Too Many Requests", "{}".to_string(), None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/v1/feedback", listener.local_addr().unwrap());

            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let n = socket.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);
                assert!(req_str.starts_with("POST /v1/feedback HTTP/1.1"));
                assert!(
                    req_str
                        .to_ascii_lowercase()
                        .contains("authorization: bearer sk-tm-feedback-secret-889900")
                );
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            });

            let res = post_feedback_payload(&client, &url, secret, &payload).await;
            server.await.unwrap();

            match ok_id {
                Some(id) => assert_eq!(res.unwrap().id, id),
                None => assert!(res.is_err()),
            }
        }
    }

    #[test]
    fn rejects_unknown_categories_and_truncates_utf16_task_fields() {
        let log = Diagnostics::in_memory();
        let bad_req = FeedbackRequest {
            platform: Some("agy".into()),
            categories: vec!["installFailed".into()],
            description: "old english category should fail locally".into(),
            images: Vec::new(),
            api_key_override: None,
        };
        assert!(
            build_feedback_payload(&bad_req, FeedbackStage::Failed, None, "sk-test-12345678", &log)
                .is_err()
        );

        log.record_task_summary(
            DoctorTaskRecord {
                component: "agy".into(),
                stage: "a".repeat(80),
                deterministic_error: "😀".repeat(600),
                doctor_triggered: false,
                doctor_engine: None,
                engine_source: None,
                trigger_code: None,
                post_verify_passed: None,
                doctor_model: Some("m".repeat(300)),
                outcome: "probe_failed_extra_long_status_string_over_32_units".into(),
                rounds: 0,
                exit_code: Some(1),
                elapsed_ms: 1234,
                summary: "详情".repeat(800),
            },
            None,
        );

        let ok_req = FeedbackRequest {
            platform: Some("agy".into()),
            categories: vec!["客户端连接".into()],
            description: "probe failed".into(),
            images: Vec::new(),
            api_key_override: None,
        };
        let payload =
            build_feedback_payload(&ok_req, FeedbackStage::Failed, Some(12), "sk-test-12345678", &log)
                .unwrap();
        assert!(payload["task"]["phase"].as_str().unwrap().encode_utf16().count() <= 32);
        assert!(payload["task"]["status"].as_str().unwrap().encode_utf16().count() <= 32);
        assert!(payload["task"]["message"].as_str().unwrap().encode_utf16().count() <= 1024);
        assert!(payload["piModel"].as_str().unwrap().encode_utf16().count() <= 256);
    }

    #[test]
    fn validates_ordered_feedback_images_and_rejects_overflow_or_spoofing() {
        let png = sample_png(1);
        let jpg = sample_jpeg(2);
        let webp = sample_webp(3);

        let ok = validate_and_decode_feedback_images(&[
            FeedbackImageAttachment {
                name: r#"C:\Users\demo\first"shot.png"#.into(),
                mime_type: "image/png".into(),
                data_base64: b64_encode(&png),
            },
            FeedbackImageAttachment {
                name: "../../second.jpg".into(),
                mime_type: "image/jpeg".into(),
                data_base64: b64_encode(&jpg),
            },
            FeedbackImageAttachment {
                name: "".into(),
                mime_type: "image/webp".into(),
                data_base64: b64_encode(&webp),
            },
        ])
        .unwrap();
        assert_eq!(ok.len(), 3);
        assert_eq!(ok[0].name, "first_shot.png");
        assert_eq!(ok[0].bytes, png);
        assert_eq!(ok[1].name, "second.jpg");
        assert_eq!(ok[1].bytes, jpg);
        assert_eq!(ok[2].name, "screenshot-3.webp");
        assert_eq!(ok[2].bytes, webp);

        // 超过 5 张报错
        let six: Vec<_> = (0..6)
            .map(|i| FeedbackImageAttachment {
                name: format!("img-{i}.png"),
                mime_type: "image/png".into(),
                data_base64: b64_encode(&sample_png(i as u8)),
            })
            .collect();
        assert!(validate_and_decode_feedback_images(&six).is_err());

        // 伪造魔数报错
        assert!(
            validate_and_decode_feedback_images(&[FeedbackImageAttachment {
                name: "fake.png".into(),
                mime_type: "image/png".into(),
                data_base64: b64_encode(b"plain text disguised as png"),
            }])
            .is_err()
        );

        // MIME 与魔数不匹配报错
        assert!(
            validate_and_decode_feedback_images(&[FeedbackImageAttachment {
                name: "wrong.jpg".into(),
                mime_type: "image/jpeg".into(),
                data_base64: b64_encode(&png),
            }])
            .is_err()
        );

        // 5 张单张 900 KiB 触发 4 MiB 总上限
        let big_five: Vec<_> = (0..5)
            .map(|i| {
                let mut raw = sample_png(i as u8);
                raw.resize(900 * 1024, b'x');
                FeedbackImageAttachment {
                    name: format!("big-{i}.png"),
                    mime_type: "image/png".into(),
                    data_base64: b64_encode(&raw),
                }
            })
            .collect();
        assert!(validate_and_decode_feedback_images(&big_five).is_err());
    }

    #[tokio::test]
    async fn posts_binary_multipart_feedback_with_ordered_images() {
        let log = Diagnostics::in_memory();
        let secret = "sk-tm-multipart-test-990011";
        let req = FeedbackRequest {
            platform: Some("claude".into()),
            categories: vec!["客户端连接".into()],
            description: "带两张截图反馈".into(),
            images: vec![
                FeedbackImageAttachment {
                    name: "shot-a.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: b64_encode(&sample_png(11)),
                },
                FeedbackImageAttachment {
                    name: "shot-b.webp".into(),
                    mime_type: "image/webp".into(),
                    data_base64: b64_encode(&sample_webp(22)),
                },
            ],
            api_key_override: None,
        };
        let payload =
            build_feedback_payload(&req, FeedbackStage::Ready, Some(5), secret, &log).unwrap();
        let decoded = validate_and_decode_feedback_images(&req.images).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/feedback", listener.local_addr().unwrap());
        let expected_uuid = "a1b2c3d4-e5f6-4789-abcd-ef0123456789";

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let n = socket.read(&mut buf).await.unwrap();
            let raw = &buf[..n];
            let text = String::from_utf8_lossy(raw);
            assert!(text.starts_with("POST /v1/feedback HTTP/1.1"));
            assert!(text.to_ascii_lowercase().contains("content-type: multipart/form-data; boundary=----tokenmatrixfeedback"));
            let idx_report = text.find("name=\"report\"").expect("report part");
            let idx_a = text.find("filename=\"shot-a.png\"").expect("first image");
            let idx_b = text.find("filename=\"shot-b.webp\"").expect("second image");
            assert!(idx_report < idx_a && idx_a < idx_b, "parts must preserve exact user order");
            assert!(raw.windows(sample_png(11).len()).any(|w| w == sample_png(11).as_slice()));
            assert!(raw.windows(sample_webp(22).len()).any(|w| w == sample_webp(22).as_slice()));

            let body = json!({ "id": expected_uuid }).to_string();
            let resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let receipt = post_feedback_multipart(&client, &url, secret, &payload, &decoded)
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(receipt.id, expected_uuid);
    }
}
