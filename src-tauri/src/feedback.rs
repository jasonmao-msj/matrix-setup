use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::models;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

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
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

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
pub struct FeedbackRequest {
    pub platform: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub description: String,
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

    let payload = build_feedback_payload(&req, stage, elapsed_seconds, &raw_key, log)?;
    let endpoint = effective_feedback_endpoint();

    let is_loopback = reqwest::Url::parse(&endpoint)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "127.0.0.1" | "localhost" | "::1" | "[::1]"))
        })
        .unwrap_or(false);

    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT);
    if is_loopback {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| format!("初始化反馈客户端失败: {e}"))?;

    let receipt = post_feedback_payload(&client, &endpoint, &raw_key, &payload).await?;
    log.write_stage(
        "INFO",
        "feedback.sent",
        format!("诊断反馈已提交，回执单号: {}", receipt.id),
        Some(&raw_key),
    );
    Ok(receipt)
}

pub async fn post_feedback_payload(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    payload: &Value,
) -> Result<FeedbackReceipt, String> {
    let mut resp = client
        .post(endpoint)
        .bearer_auth(api_key)
        .json(payload)
        .send()
        .await
        .map_err(|e| {
            let redacted = Diagnostics::redact(&e.to_string(), Some(api_key));
            format!("无法连接 Token Matrix 反馈服务: {redacted}")
        })?;

    match resp.status().as_u16() {
        201 => {}
        400 => {
            return Err("诊断反馈格式校验未通过（HTTP 400），请升级安装助手或精简内容后重试".into());
        }
        401 | 403 => {
            return Err("当前账号登录状态已失效，请重新登录后再试".into());
        }

        413 => {
            return Err("诊断反馈包体超出服务端 256 KiB 限制，请精简补充说明后重试".into());
        }
        429 => {
            return Err("反馈提交过于频繁，请稍候片刻再试".into());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DoctorTaskRecord;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
}

