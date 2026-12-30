//! Token Matrix 模型网关确定性鉴权与动态模型规划引擎
//!
//! 对照线上 `GET /v1/models` 协议，使用纯确定性 Rust 逻辑（零 AI 调用）完成：
//! 1. API Key 真实网关鉴权与细粒度状态码诊断（401/403/402/400 额度耗尽/429/空列表）。
//! 2. 按当前密钥实际授权的 `(family, tools)` 自动规划本次要激活的编程 Agent，未授权 Agent 自动标记跳过。
//! 3. 按确定性版本与旗舰等级规则为每个已授权 Agent 选出首选模型，并为 5% 自愈层选出 `doctor_model`。

use crate::bundle::ComponentId;
use crate::credential::{key_fingerprint, validate_api_key};
use crate::diagnostics::Diagnostics;
use crate::installer::ccswitch::{
    AgentSelection, ClaudeCatalogItem, ClaudeTierModels, GATEWAY_OPENAI_V1, GATEWAY_ROOT,
};
use crate::site_config::{CuratedProbeModel, InstallerSiteConfig, ProbeModelsByFamily};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8192;

const SPECIALIZED_TOKENS: &[&str] = &[
    "embedding",
    "embeddings",
    "rerank",
    "image",
    "imagen",
    "tts",
    "whisper",
    "transcribe",
    "audio",
    "video",
    "veo",
    "realtime",
];

const TOOL_CAPABILITIES: &[&str] = &[
    "tools",
    "tool_use",
    "tool_calling",
    "function_calling",
    "tool-calling",
    "function-calling",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProbeModelSpec {
    pub id: String,
    pub tier: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentModelPlan {
    pub authorized: bool,
    pub preferred_model: Option<String>,
    pub candidate_count: usize,
    #[serde(default)]
    pub candidate_models: Vec<String>,
    #[serde(default)]
    pub probe_models: Vec<ProbeModelSpec>,
}

impl AgentModelPlan {
    pub fn skipped() -> Self {
        Self {
            authorized: false,
            preferred_model: None,
            candidate_count: 0,
            candidate_models: Vec::new(),
            probe_models: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelPlan {
    pub key_fingerprint: String,
    pub total_models: usize,
    pub families: Vec<String>,
    pub codex: AgentModelPlan,
    pub claude: AgentModelPlan,
    pub agy: AgentModelPlan,
    pub grok: AgentModelPlan,
    pub doctor_model: Option<String>,
    /// 官网「模型价格」清单与当前账号授权取交集后的 Claude 展示目录，用于安装期预热
    /// `~/.claude/cache/gateway-models.json` 及生成 `ANTHROPIC_DEFAULT_*_MODEL_NAME` 友好展示名。
    pub claude_catalog: Vec<ClaudeCatalogItem>,
    /// 官网「模型价格」清单与当前账号授权取交集后的 Codex 展示模型（仅在在线目录不可达的静态降级模式使用）。
    pub codex_curated_models: Vec<String>,
}

impl ModelPlan {
    pub fn to_agent_selection(&self) -> AgentSelection {
        self.to_agent_selection_with_site(None)
    }

    pub fn to_agent_selection_with_site(
        &self,
        site_cfg: Option<&InstallerSiteConfig>,
    ) -> AgentSelection {
        let claude_tiers = if self.claude.authorized {
            select_claude_tier_models_with_catalog(
                &self.claude.candidate_models,
                &self.claude_catalog,
            )
        } else {
            ClaudeTierModels::default()
        };
        let claude_catalog = if !self.claude.authorized {
            Vec::new()
        } else if !self.claude_catalog.is_empty() {
            self.claude_catalog.clone()
        } else {
            synthesize_claude_catalog_from_tiers(&claude_tiers)
        };
        let codex_models = if !self.codex_curated_models.is_empty() {
            self.codex_curated_models.clone()
        } else {
            self.codex.candidate_models.clone()
        };
        AgentSelection {
            codex_model: self.codex.preferred_model.clone(),
            codex_models,
            codex_remote_catalog_url: site_cfg.and_then(|c| c.codex_remote_catalog_url.clone()),
            claude_model: self.claude.preferred_model.clone(),
            claude_tiers,
            claude_catalog,
            claude_gateway_discovery_enabled: site_cfg
                .is_some_and(|c| c.claude_gateway_discovery_enabled),
            agy_model: self.agy.preferred_model.clone(),
            grok_model: self.grok.preferred_model.clone(),
        }
    }

    pub fn plan_for(&self, id: ComponentId) -> Option<&AgentModelPlan> {
        match id {
            ComponentId::Codex => Some(&self.codex),
            ComponentId::Claude => Some(&self.claude),
            ComponentId::Agy => Some(&self.agy),
            ComponentId::Grok => Some(&self.grok),
            _ => None,
        }
    }

    pub fn is_agent_authorized(&self, id: ComponentId) -> bool {
        self.plan_for(id).is_some_and(|p| p.authorized)
    }

    pub fn authorized_agents(&self) -> Vec<ComponentId> {
        ComponentId::CLIS
            .into_iter()
            .filter(|&id| self.is_agent_authorized(id))
            .collect()
    }

    /// 按确定性优先级返回当前账号可用的 AI 自愈引擎候选链：
    /// Codex CLI -> Claude Code -> Antigravity CLI。
    pub fn doctor_candidates(&self) -> Vec<crate::doctor::DoctorCandidate> {
        let mut out = Vec::new();
        if let Some(model) = self
            .codex
            .preferred_model
            .clone()
            .or_else(|| self.doctor_model.clone())
        {
            out.push(crate::doctor::DoctorCandidate {
                engine: ComponentId::Codex,
                model,
                candidate_models: self.codex.candidate_models.clone(),
            });
        }
        if self.claude.authorized {
            if let Some(model) = self.claude.preferred_model.clone() {
                out.push(crate::doctor::DoctorCandidate {
                    engine: ComponentId::Claude,
                    model,
                    candidate_models: self.claude.candidate_models.clone(),
                });
            }
        }
        if self.agy.authorized {
            if let Some(model) = self.agy.preferred_model.clone() {
                out.push(crate::doctor::DoctorCandidate {
                    engine: ComponentId::Agy,
                    model,
                    candidate_models: self.agy.candidate_models.clone(),
                });
            }
        }
        out
    }

    /// 返回最高优先级的可用自愈模型（用于诊断摘要与模型记录）。
    pub fn primary_doctor_model(&self) -> Option<&str> {
        self.codex
            .preferred_model
            .as_deref()
            .or(self.doctor_model.as_deref())
            .or_else(|| {
                if self.claude.authorized {
                    self.claude.preferred_model.as_deref()
                } else {
                    None
                }
            })
            .or_else(|| {
                if self.agy.authorized {
                    self.agy.preferred_model.as_deref()
                } else {
                    None
                }
            })
    }
}

/// 解析生效的网关根地址：生产环境固定为 `https://token-matrix.com`；
/// 仅当 `TOKEN_MATRIX_GATEWAY_URL` 指向本机回环地址 (`127.0.0.1` / `localhost` / `::1`) 时允许本地集成测试覆盖。
pub fn effective_gateway_root() -> String {
    if let Ok(raw) = std::env::var("TOKEN_MATRIX_GATEWAY_URL") {
        let trimmed = raw.trim().trim_end_matches('/');
        if let Ok(parsed) = reqwest::Url::parse(trimmed) {
            let is_http = matches!(parsed.scheme(), "http" | "https");
            let is_loopback = matches!(
                parsed.host_str(),
                Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
            );
            if is_http && is_loopback {
                let mut base = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap());
                if let Some(port) = parsed.port() {
                    base.push_str(&format!(":{port}"));
                }
                return base;
            }
        }
    }
    GATEWAY_ROOT.to_owned()
}

pub fn effective_gateway_openai_v1() -> String {
    let root = effective_gateway_root();
    if root == GATEWAY_ROOT {
        GATEWAY_OPENAI_V1.to_owned()
    } else {
        format!("{root}/v1")
    }
}

/// 请求 Token Matrix `/v1/models` 校验 API Key 并生成动态模型激活计划。
pub async fn verify_key_and_plan(api_key: &str, log: &Diagnostics) -> Result<ModelPlan, String> {
    let gateway_v1 = effective_gateway_openai_v1();
    verify_key_and_plan_with_base(api_key, &gateway_v1, log).await
}

pub async fn verify_key_and_plan_with_base(
    api_key: &str,
    gateway_v1_url: &str,
    log: &Diagnostics,
) -> Result<ModelPlan, String> {
    let validated = validate_api_key(api_key)?;
    let url = format!("{}/models", gateway_v1_url.trim_end_matches('/'));

    let is_loopback_target = reqwest::Url::parse(&url)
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
    if is_loopback_target {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| format!("初始化网关校验客户端失败: {e}"))?;

    let started = Instant::now();
    let mut response = match client.get(&url).bearer_auth(&*validated).send().await {
        Ok(resp) => resp,
        Err(first_err) => {
            // 国内网络若存在失效系统代理导致连接网关失败，自动回退直连重试一次
            let direct_try = if !is_loopback_target {
                Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(CONNECT_TIMEOUT)
                    .timeout(REQUEST_TIMEOUT)
                    .build()
                    .ok()
            } else {
                None
            };
            let retried = match direct_try {
                Some(dc) => dc.get(&url).bearer_auth(&*validated).send().await.or(Err(first_err)),
                None => Err(first_err),
            };
            retried.map_err(|e| {
                let reason = if e.is_timeout() {
                    "连接或响应超时"
                } else if e.is_redirect() {
                    "网关返回了不受信任的重定向"
                } else if e.is_connect() {
                    "无法建立网络连接"
                } else {
                    "网络传输异常"
                };
                log.record(
                    format!(
                        "[模型网关] GET /v1/models 请求失败 ({reason}，耗时 {}ms)",
                        started.elapsed().as_millis()
                    ),
                    Some(&validated),
                );
                format!("暂时无法连接 Token Matrix 模型网关（{reason}），请检查网络后重试")
            })?
        }
    };

    let status = response.status();
    let code = status.as_u16();
    if status.is_redirection() {
        log.record(
            format!("[模型网关] GET /v1/models 拒绝重定向状态 HTTP {code}"),
            Some(&validated),
        );
        return Err("模型网关返回了异常重定向响应，已安全中止鉴权".into());
    }

    if !status.is_success() && !matches!(code, 400 | 402 | 403 | 429) {
        log.record(
            format!(
                "[模型网关] GET /v1/models 鉴权未通过 -> HTTP {code} ({}ms)",
                started.elapsed().as_millis()
            ),
            Some(&validated),
        );
        return Err(classify_gateway_error(code, ""));
    }

    let max_bytes = if status.is_success() {
        MAX_CATALOG_BYTES
    } else {
        MAX_ERROR_BODY_BYTES
    };
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        "读取 Token Matrix 模型列表响应超时或中断，请检查网络后重试".to_string()
    })? {
        if body.len() + chunk.len() > max_bytes {
            return Err(if status.is_success() {
                "模型网关返回的列表体积超出安全上限".into()
            } else {
                classify_gateway_error(code, "")
            });
        }
        body.extend_from_slice(&chunk);
    }

    log.record(
        format!(
            "[模型网关] GET /v1/models -> HTTP {code}，耗时 {}ms，大小 {}B",
            started.elapsed().as_millis(),
            body.len()
        ),
        Some(&validated),
    );

    if !status.is_success() {
        let text = String::from_utf8_lossy(&body);
        return Err(classify_gateway_error(code, &text));
    }

    let doc: Value = serde_json::from_slice(&body)
        .map_err(|_| "模型网关返回的 JSON 格式无效，请稍后重试".to_string())?;

    let mut plan = plan_models_from_catalog(&doc)?;
    plan.key_fingerprint = key_fingerprint(&validated);

    let active_summary: Vec<String> = ComponentId::CLIS
        .into_iter()
        .filter_map(|id| {
            plan.plan_for(id)
                .and_then(|p| p.preferred_model.as_ref())
                .map(|m| format!("{} -> {}", id.title(), sanitize_model_for_log(m, &validated)))
        })
        .collect();

    log.record(
        format!(
            "[模型规划] 鉴权通过（共 {} 个模型，已激活 {}）",
            plan.total_models,
            active_summary.join(" / ")
        ),
        Some(&validated),
    );

    Ok(plan)
}

pub const SUBSCRIPTION_QUOTA_LIMIT_MESSAGE: &str =
    "当前订阅配额或时段窗口已触顶，请等待自动恢复，或前往官网工作台开启模型钱包超额使用";

pub fn classify_gateway_error(status: u16, body: &str) -> String {
    if matches!(status, 400 | 403 | 429) && is_subscription_quota_limited_text(body) {
        return SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into();
    }
    if status == 402 || (matches!(status, 400 | 403 | 429) && is_quota_exhausted_text(body)) {
        return "当前模型钱包余额不足，请前往官网充值后继续".into();
    }
    match status {
        401 => "当前账号登录状态无效或已失效，请重新登录".into(),
        403 => "当前账号暂无模型访问权限，请前往官网检查".into(),
        429 => "请求过于频繁，请稍后重试".into(),
        _ => format!("服务暂时不可用（HTTP {status}），请稍后重试"),
    }
}

/// 判定网关响应或 CLI 探针错误是否属于「订阅配额/时段窗口/系列封顶触顶」。
/// 与「模型钱包余额不足」严格区分，以便引导用户等待恢复或前往官网工作台开启模型钱包超额使用。
pub fn is_subscription_quota_limited_text(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if lower.contains("subscription_quota")
        || lower.contains("subscription_limit")
        || lower.contains("subscription_window")
        || lower.contains("subscription_cap")
        || lower.contains("subscription_exhausted")
        || lower.contains("subscription_period")
        || lower.contains("cap_reached")
        || lower.contains("quota_reached")
        || lower.contains("quota_renew")
        || lower.contains("family_cap")
        || lower.contains("period_quota")
        || lower.contains("window_5h")
        || lower.contains("window_1d")
        || lower.contains("window_7d")
        || lower.contains("fallback_to_payg")
        || body.contains("订阅配额")
        || body.contains("订阅额度")
        || body.contains("订阅周期")
        || body.contains("订阅窗口")
        || body.contains("订阅封顶")
        || body.contains("订阅限额")
        || body.contains("时段窗口")
        || body.contains("窗口额度")
        || body.contains("系列封顶")
        || body.contains("超额使用")
        || body.contains("本周期的额度")
        || body.contains("本周期额度")
        || body.contains("周期额度")
        || body.contains("额度已触顶")
        || body.contains("配额已触顶")
        || body.contains("配额已用完")
        || body.contains("配额触顶")
    {
        return true;
    }
    if body.contains("内的") && body.contains("额度已用完") {
        return true;
    }
    if body.contains("订阅")
        && (body.contains("已用完")
            || body.contains("已耗尽")
            || body.contains("触顶")
            || body.contains("上限")
            || body.contains("限额"))
    {
        return true;
    }
    false
}

/// 统一判定网关响应、官网提示或 CLI 探针错误是否属于「模型钱包余额/额度不足」（不含订阅窗口/封顶触顶）。
pub fn is_quota_exhausted_text(body: &str) -> bool {
    if is_subscription_quota_limited_text(body) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("insufficient_quota")
        || lower.contains("insufficient_balance")
        || lower.contains("insufficient balance")
        || lower.contains("payg_empty")
        || lower.contains("payment required")
        || body.contains("模型钱包余额不足")
        || body.contains("余额不足")
        || body.contains("余额已用完")
        || body.contains("余额已耗尽")
        || body.contains("充值满")
        || body.contains("额度不足")
        || body.contains("额度已用完")
        || body.contains("额度已耗尽")
}

/// 判断是否属于账号计费/配额阻塞（模型钱包余额不足或订阅配额/时段窗口触顶）。
pub fn is_quota_or_subscription_limit_text(body: &str) -> bool {
    is_subscription_quota_limited_text(body) || is_quota_exhausted_text(body)
}

#[derive(Debug, Clone)]
struct CatalogModel {
    model: String,
    family: String,
    tools: Vec<String>,
    endpoints: Option<Vec<String>>,
    protocols: Option<Vec<String>>,
    engines: Option<Vec<String>>,
    capabilities: Option<Vec<String>>,
    created: Option<i64>,
}

/// 纯确定性函数：解析 `/v1/models` 响应体并生成各 Agent 激活与首选模型规划。
pub fn plan_models_from_catalog(doc: &Value) -> Result<ModelPlan, String> {
    let rows = doc
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "模型网关响应缺少有效的 data 数组".to_string())?;

    if rows.is_empty() {
        return Err("当前账号暂未开通可用模型，请先前往官网确认".into());
    }

    let mut catalog = Vec::with_capacity(rows.len());
    for row in rows {
        catalog.push(parse_single_row(row)?);
    }

    let usable: Vec<&CatalogModel> = catalog
        .iter()
        .filter(|m| !m.family.is_empty() && is_usable_text_model(m))
        .collect();

    let mut families = Vec::new();
    for m in &usable {
        if !families.contains(&m.family) {
            families.push(m.family.clone());
        }
    }

    let codex = build_agent_plan_from_descriptor(ComponentId::Codex, &usable);
    let claude = build_agent_plan_from_descriptor(ComponentId::Claude, &usable);
    let agy = build_agent_plan_from_descriptor(ComponentId::Agy, &usable);
    let grok = build_agent_plan_from_descriptor(ComponentId::Grok, &usable);

    if !codex.authorized && !claude.authorized && !agy.authorized && !grok.authorized {
        return Err("当前账号暂未开通可用的编程模型，请先前往官网确认".into());
    }

    let doctor_model = select_doctor_model(&usable);

    Ok(ModelPlan {
        key_fingerprint: String::new(),
        total_models: catalog.len(),
        families,
        codex,
        claude,
        agy,
        grok,
        doctor_model,
        claude_catalog: Vec::new(),
        codex_curated_models: Vec::new(),
    })
}

fn parse_single_row(row: &Value) -> Result<CatalogModel, String> {
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "模型网关列表中存在缺少 id 的无效条目".to_string())?
        .to_owned();

    let alias = row
        .get("model")
        .or_else(|| row.get("runtime_model"))
        .or_else(|| row.get("call_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_model_name(s));

    let model = alias.unwrap_or(&id).to_owned();
    let family = row
        .get("family")
        .and_then(Value::as_str)
        .map(normalize_tag)
        .unwrap_or_default();

    let tools = parse_optional_string_list(row.get("tools"))?.unwrap_or_default();
    let endpoints = parse_optional_string_list(row.get("endpoints"))?;
    let engines = parse_optional_string_list(
        row.get("compatible_engines").or_else(|| row.get("engines")),
    )?;
    let protocols = parse_optional_string_list(
        row.get("api_protocols")
            .or_else(|| row.get("supported_protocols"))
            .or_else(|| row.get("protocols")),
    )?;
    let capabilities = parse_optional_string_list(row.get("capabilities"))?;
    let created = parse_created_timestamp(row);

    Ok(CatalogModel {
        model,
        family,
        tools,
        endpoints,
        protocols,
        engines,
        capabilities,
        created,
    })
}

fn parse_optional_string_list(val: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let arr = v
        .as_array()
        .ok_or_else(|| "模型网关元数据字段格式无效".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "模型网关元数据数组包含非字符串元素".to_string())?;
        out.push(s.to_owned());
    }
    Ok(Some(out))
}

fn parse_created_timestamp(row: &Value) -> Option<i64> {
    if let Some(n) = row.get("created").and_then(Value::as_i64) {
        if (1..10_000_000_000).contains(&n) {
            return Some(n);
        }
        if (1_000_000_000_000..10_000_000_000_000).contains(&n) {
            return Some(n / 1000);
        }
    }
    row.get("created_at")
        .and_then(Value::as_str)
        .and_then(parse_iso8601_unix_secs)
}

fn parse_iso8601_unix_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 10 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (mut hour, mut min, mut sec) = (0i64, 0i64, 0i64);
    if s.len() >= 19 && matches!(bytes[10], b'T' | b't' | b' ') && bytes[13] == b':' && bytes[16] == b':' {
        hour = s.get(11..13)?.parse().ok()?;
        min = s.get(14..16)?.parse().ok()?;
        sec = s.get(17..19)?.parse().ok()?;
    }

    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

fn normalize_tag(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

pub fn is_valid_model_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._/:".contains(&c))
}

fn has_specialized_token(text: &str) -> bool {
    text.split(['-', '/', '.', '_'])
        .filter(|seg| !seg.is_empty())
        .any(|seg| {
            SPECIALIZED_TOKENS
                .iter()
                .any(|sp| seg.eq_ignore_ascii_case(sp))
        })
}

fn is_usable_text_model(m: &CatalogModel) -> bool {
    if !is_valid_model_name(&m.model) || has_specialized_token(&m.model) {
        return false;
    }
    match &m.capabilities {
        Some(caps) if !caps.is_empty() => caps.iter().any(|c| !has_specialized_token(c)),
        _ => true,
    }
}

fn build_agent_plan_from_descriptor(
    agent: ComponentId,
    usable: &[&CatalogModel],
) -> AgentModelPlan {
    let desc = agent.descriptor();
    let Some(expected_family) = desc.model_family else {
        return AgentModelPlan::skipped();
    };
    build_agent_plan(agent, expected_family, desc.accepted_tools, usable)
}

fn build_agent_plan(
    agent: ComponentId,
    expected_family: &str,
    accepted_tools: &[&str],
    usable: &[&CatalogModel],
) -> AgentModelPlan {
    let candidates: Vec<&CatalogModel> = usable
        .iter()
        .copied()
        .filter(|m| {
            m.family == expected_family
                && m.tools.iter().any(|t| {
                    let norm = t.trim().to_ascii_lowercase().replace('_', "-");
                    accepted_tools.iter().any(|expected| norm == *expected)
                })
        })
        .collect();

    if candidates.is_empty() {
        return AgentModelPlan::skipped();
    }

    let ranked = rank_candidates(agent, &candidates);
    let preferred = ranked.first().cloned();
    let probe_models = select_fallback_probe_models(agent, &ranked);
    AgentModelPlan {
        authorized: true,
        preferred_model: preferred,
        candidate_count: candidates.len(),
        candidate_models: ranked,
        probe_models,
    }
}

fn infer_probe_tier_label(agent: ComponentId, model: &str) -> String {
    let base = model_basename(model);
    let tokens: Vec<&str> = base
        .split(['-', '.', '_'])
        .filter(|s| !s.is_empty())
        .collect();
    let has = |t: &str| tokens.iter().any(|x| *x == t);
    match agent {
        ComponentId::Codex => {
            if has("astra") || has("codex") || has("pro") {
                "旗舰".into()
            } else if has("sol") {
                "日常".into()
            } else if has("luna") || has("terra") || has("mini") || has("nano") {
                "普通".into()
            } else {
                "主模型".into()
            }
        }
        ComponentId::Claude => {
            if has("opus") || has("fable") {
                "旗舰".into()
            } else if has("sonnet") {
                "日常".into()
            } else if has("haiku") {
                "普通".into()
            } else {
                "主模型".into()
            }
        }
        ComponentId::Agy => {
            if has("carbon") || has("pro") {
                "旗舰".into()
            } else if has("neon") {
                "日常".into()
            } else if has("hydrogen") || has("flash") || has("lite") {
                "普通".into()
            } else {
                "主模型".into()
            }
        }
        ComponentId::Grok => {
            if has("fast") || has("mini") || has("lite") || has("non") {
                "普通".into()
            } else {
                "旗舰".into()
            }
        }
        _ => "主模型".into(),
    }
}

/// 当服务端精选主模型清单不可用时，按确定性规则从已授权模型中挑选最多 3 个代表档位（旗舰 / 日常 / 普通）。
pub fn select_fallback_probe_models(agent: ComponentId, ranked: &[String]) -> Vec<ProbeModelSpec> {
    if ranked.is_empty() {
        return Vec::new();
    }
    let mut picked: Vec<ProbeModelSpec> = Vec::new();
    fn push_unique(picked: &mut Vec<ProbeModelSpec>, id: &str, tier: &str) {
        if !picked.iter().any(|p| p.id.eq_ignore_ascii_case(id)) {
            picked.push(ProbeModelSpec {
                id: id.to_owned(),
                tier: tier.to_owned(),
            });
        }
    }

    let find_by_tokens = |keywords: &[&str]| -> Option<&String> {
        ranked.iter().find(|m| {
            let base = model_basename(m);
            base.split(['-', '.', '_'])
                .any(|tok| keywords.iter().any(|kw| tok == *kw))
        })
    };

    match agent {
        ComponentId::Codex => {
            if let Some(m) = find_by_tokens(&["astra", "codex"]) {
                push_unique(&mut picked, m, "旗舰");
            }
            if let Some(m) = find_by_tokens(&["sol"]) {
                push_unique(&mut picked, m, "日常");
            }
            if let Some(m) = find_by_tokens(&["luna", "mini", "terra"]) {
                push_unique(&mut picked, m, "普通");
            }
        }
        ComponentId::Claude => {
            if let Some(m) = find_by_tokens(&["opus"]) {
                push_unique(&mut picked, m, "旗舰");
            }
            if let Some(m) = find_by_tokens(&["sonnet"]) {
                push_unique(&mut picked, m, "日常");
            }
            if let Some(m) = find_by_tokens(&["haiku"]) {
                push_unique(&mut picked, m, "普通");
            }
        }
        ComponentId::Agy => {
            if let Some(m) = find_by_tokens(&["carbon", "pro"]) {
                push_unique(&mut picked, m, "旗舰");
            }
            if let Some(m) = find_by_tokens(&["neon"]) {
                push_unique(&mut picked, m, "日常");
            }
            if let Some(m) = find_by_tokens(&["hydrogen", "flash"]) {
                push_unique(&mut picked, m, "普通");
            }
        }
        ComponentId::Grok => {
            if let Some(primary) = ranked.first() {
                let tier = infer_probe_tier_label(ComponentId::Grok, primary);
                push_unique(&mut picked, primary, &tier);
            }
            if let Some(fast) = find_by_tokens(&["fast", "mini"]) {
                push_unique(&mut picked, fast, "普通");
            }
        }
        _ => {}
    }

    if picked.is_empty() {
        for m in ranked.iter().take(3) {
            let tier = infer_probe_tier_label(agent, m);
            push_unique(&mut picked, m, &tier);
        }
    }
    picked
}

fn find_authorized_match(authorized: &[String], curated_id: &str) -> Option<String> {
    let target = curated_id.trim();
    if target.is_empty() {
        return None;
    }
    if let Some(exact) = authorized
        .iter()
        .find(|cand| cand.eq_ignore_ascii_case(target))
    {
        return Some(exact.clone());
    }
    let target_base = model_basename(target);
    authorized
        .iter()
        .find(|cand| model_basename(cand) == target_base)
        .cloned()
}

fn apply_curated_to_agent(
    agent: ComponentId,
    agent_plan: &mut AgentModelPlan,
    curated: &[CuratedProbeModel],
) {
    if !agent_plan.authorized || agent_plan.candidate_models.is_empty() {
        return;
    }
    let mut matched: Vec<ProbeModelSpec> = Vec::new();
    for item in curated {
        if let Some(auth_id) = find_authorized_match(&agent_plan.candidate_models, &item.id) {
            if !matched.iter().any(|m| m.id.eq_ignore_ascii_case(&auth_id)) {
                let tier = if item.tier.trim().is_empty() {
                    infer_probe_tier_label(agent, &auth_id)
                } else {
                    item.tier.trim().to_owned()
                };
                matched.push(ProbeModelSpec { id: auth_id, tier });
            }
        }
    }

    if matched.is_empty() {
        agent_plan.probe_models = select_fallback_probe_models(agent, &agent_plan.candidate_models);
        return;
    }

    // 将后台精选主模型按管理员配置顺序置顶，其余已授权模型保序跟在后面
    let mut reordered: Vec<String> = matched.iter().map(|m| m.id.clone()).collect();
    for cand in &agent_plan.candidate_models {
        if !reordered.iter().any(|r| r.eq_ignore_ascii_case(cand)) {
            reordered.push(cand.clone());
        }
    }
    agent_plan.candidate_models = reordered;

    // 同步首选模型：Claude 优先精选 Sonnet（无则取首位精选），Codex / Antigravity 取首位精选（旗舰）
    agent_plan.preferred_model = match agent {
        ComponentId::Claude => matched
            .iter()
            .find(|m| {
                model_basename(&m.id)
                    .split(['-', '.', '_'])
                    .any(|tok| tok == "sonnet")
            })
            .or_else(|| matched.first())
            .map(|m| m.id.clone()),
        _ => matched.first().map(|m| m.id.clone()),
    };

    agent_plan.probe_models = matched;
}

/// 将服务端管理员维护的主模型清单（旗舰 / 日常 / 普通）与当前 API Key 实际授权模型取交集，
/// 同步置顶到 `candidate_models`、更新 `preferred_model` / `probe_models` / `doctor_model`，
/// 并沉淀 Claude 预热目录与 Codex 精选展示清单。
pub fn apply_curated_probe_models(plan: &mut ModelPlan, curated: &ProbeModelsByFamily) {
    let codex_curated: Vec<String> = if plan.codex.authorized {
        let mut ids = Vec::new();
        for item in &curated.gpt {
            if let Some(auth_id) = find_authorized_match(&plan.codex.candidate_models, &item.id) {
                if !ids.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&auth_id)) {
                    ids.push(auth_id);
                }
            }
        }
        ids
    } else {
        Vec::new()
    };

    let claude_catalog: Vec<ClaudeCatalogItem> = if plan.claude.authorized {
        let mut items: Vec<ClaudeCatalogItem> = Vec::new();
        for item in &curated.claude {
            if let Some(auth_id) = find_authorized_match(&plan.claude.candidate_models, &item.id) {
                if !items.iter().any(|e| e.id.eq_ignore_ascii_case(&auth_id)) {
                    let display_name = {
                        let t = item.name.trim();
                        if t.is_empty() { None } else { Some(t.to_owned()) }
                    };
                    let description = {
                        let t = item.tier.trim();
                        if t.is_empty() { None } else { Some(t.to_owned()) }
                    };
                    items.push(ClaudeCatalogItem {
                        id: auth_id,
                        display_name,
                        description,
                    });
                }
            }
        }
        items
    } else {
        Vec::new()
    };

    apply_curated_to_agent(ComponentId::Codex, &mut plan.codex, curated.for_family("gpt"));
    apply_curated_to_agent(ComponentId::Claude, &mut plan.claude, curated.for_family("claude"));
    apply_curated_to_agent(ComponentId::Agy, &mut plan.agy, curated.for_family("gemini"));
    apply_curated_to_agent(ComponentId::Grok, &mut plan.grok, curated.for_family("grok"));
    plan.codex_curated_models = codex_curated;
    plan.claude_catalog = claude_catalog;
    if plan.codex.authorized {
        if let Some(pref) = &plan.codex.preferred_model {
            plan.doctor_model = Some(pref.clone());
        }
    }
}

fn select_doctor_model(usable: &[&CatalogModel]) -> Option<String> {
    let pool: Vec<&CatalogModel> = usable
        .iter()
        .copied()
        .filter(|m| m.family == "gpt" && supports_openai_responses(m))
        .collect();
    if pool.is_empty() {
        return None;
    }
    rank_candidates(ComponentId::Codex, &pool).into_iter().next()
}

fn supports_openai_responses(m: &CatalogModel) -> bool {
    if let Some(endpoints) = &m.endpoints {
        return endpoints.iter().any(|e| e.trim() == "POST /v1/responses");
    }
    if let Some(protocols) = &m.protocols {
        return protocols.iter().any(|p| {
            matches!(
                normalize_tag(p).as_str(),
                "responses" | "openai-responses"
            )
        });
    }
    if let Some(engines) = &m.engines {
        if engines
            .iter()
            .any(|e| normalize_tag(e).trim_end_matches("-cli") == "codex")
        {
            return true;
        }
    }
    let base = model_basename(&m.model);
    base.starts_with("gpt-")
        || base == "o1"
        || base == "o3"
        || base == "o4"
        || base.starts_with("o1-")
        || base.starts_with("o3-")
        || base.starts_with("o4-")
}

fn model_basename(model: &str) -> String {
    model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase()
}

fn rank_candidates(agent: ComponentId, candidates: &[&CatalogModel]) -> Vec<String> {
    let mut indexed: Vec<(usize, &CatalogModel)> = candidates.iter().copied().enumerate().collect();
    indexed.sort_by(|(idx_a, a), (idx_b, b)| {
        candidate_rank_key(agent, b, *idx_b).cmp(&candidate_rank_key(agent, a, *idx_a))
    });
    let mut seen = Vec::with_capacity(indexed.len());
    let mut ranked = Vec::with_capacity(indexed.len());
    for (_, m) in indexed {
        let key = m.model.to_ascii_lowercase();
        if seen.iter().any(|existing: &String| existing == &key) {
            continue;
        }
        seen.push(key);
        ranked.push(m.model.clone());
    }
    ranked
}

fn candidate_rank_key(
    agent: ComponentId,
    m: &CatalogModel,
    original_index: usize,
) -> (bool, (u32, u32, u32), u8, u32, i64, u8, Reverse<usize>) {
    let base = model_basename(&m.model);
    let tokens: Vec<&str> = base
        .split(['-', '.', '_'])
        .filter(|s| !s.is_empty())
        .collect();

    let has_token = |target: &str| tokens.iter().any(|t| *t == target);
    let is_common_light =
        has_token("mini") || has_token("nano") || has_token("lite") || has_token("micro");

    let (is_full_tier, role_affinity) = match agent {
        ComponentId::Codex => {
            let is_codex_light =
                is_common_light || has_token("flash") || has_token("terra") || has_token("luna");
            let full = !is_codex_light;
            let affinity = if has_token("codex") || has_token("astra") {
                3
            } else if has_token("sol") {
                2
            } else if !is_codex_light {
                1
            } else if has_token("terra") {
                1
            } else {
                0
            };
            (full, affinity)
        }
        ComponentId::Claude => {
            let full = !is_common_light && !has_token("haiku");
            let affinity = if has_token("fable") {
                4
            } else if has_token("sonnet") {
                3
            } else if has_token("opus") {
                2
            } else if !has_token("haiku") {
                1
            } else {
                0
            };
            (full, affinity)
        }
        ComponentId::Agy => {
            let is_agy_light = is_common_light || has_token("flash") || has_token("hydrogen");
            let full = !is_agy_light;
            let affinity = if has_token("pro") || has_token("carbon") {
                3
            } else if !is_agy_light {
                2
            } else if (has_token("flash") || has_token("hydrogen")) && !has_token("lite") {
                1
            } else {
                0
            };
            (full, affinity)
        }
        ComponentId::Grok => {
            let is_grok_light = is_common_light || has_token("fast") || has_token("non");
            let full = !is_grok_light;
            let affinity = if full && !has_token("reasoning") {
                3
            } else if has_token("code") || has_token("reasoning") {
                2
            } else if full {
                1
            } else {
                0
            };
            (full, affinity)
        }
        _ => (!is_common_light, 1),
    };

    let (ver, date_stamp) = extract_model_version_and_date(&base);
    let cap_score = {
        let has_tools = m
            .capabilities
            .as_ref()
            .is_some_and(|caps| {
                caps.iter()
                    .any(|c| TOOL_CAPABILITIES.contains(&c.to_ascii_lowercase().as_str()))
            });
        let has_proto = m.protocols.is_some() || m.endpoints.is_some();
        (u8::from(has_tools) * 2) + u8::from(has_proto)
    };

    (
        is_full_tier,
        ver,
        role_affinity,
        date_stamp,
        m.created.unwrap_or(0),
        cap_score,
        Reverse(original_index),
    )
}

/// 从模型 basename 提取代数版本号 `(major, minor, patch)` 与尾部日期戳 `YYYYMMDD`。
/// 支持 `gpt-5.10`、`gpt-4o`、`claude-sonnet-4-6`、`claude-3-7-sonnet-20250219`、`gemini-2.5-pro`、`o3` 等格式。
fn extract_model_version_and_date(base: &str) -> ((u32, u32, u32), u32) {
    let mut date_stamp = 0u32;
    let mut trimmed = base;

    // 识别尾部 -YYYYMMDD 或 -YYYY-MM-DD
    if trimmed.len() >= 9 {
        let tail8 = &trimmed[trimmed.len() - 8..];
        if tail8.starts_with("20") && tail8.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(d) = tail8.parse::<u32>() {
                date_stamp = d;
                trimmed = trimmed[..trimmed.len() - 8].trim_end_matches(['-', '.', '_']);
            }
        }
    }
    if date_stamp == 0 && trimmed.len() >= 11 {
        let tail10 = &trimmed[trimmed.len() - 10..];
        let tb = tail10.as_bytes();
        if tail10.starts_with("20")
            && tb[4] == b'-'
            && tb[7] == b'-'
            && tb[0..4].iter().all(u8::is_ascii_digit)
            && tb[5..7].iter().all(u8::is_ascii_digit)
            && tb[8..10].iter().all(u8::is_ascii_digit)
        {
            let compact = format!("{}{}{}", &tail10[0..4], &tail10[5..7], &tail10[8..10]);
            if let Ok(d) = compact.parse::<u32>() {
                date_stamp = d;
                trimmed = trimmed[..trimmed.len() - 10].trim_end_matches(['-', '.', '_']);
            }
        }
    }

    let is_grok = trimmed.starts_with("grok-");
    let rest = if let Some(r) = trimmed.strip_prefix("gpt-") {
        r
    } else if let Some(r) = trimmed.strip_prefix("claude-") {
        r
    } else if let Some(r) = trimmed.strip_prefix("gemini-") {
        r
    } else if let Some(r) = trimmed.strip_prefix("grok-") {
        r
    } else if let Some(r) = trimmed.strip_prefix('o') {
        if r.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            r
        } else {
            return ((0, 0, 0), date_stamp);
        }
    } else {
        return ((0, 0, 0), date_stamp);
    };

    let parts: Vec<&str> = rest.split(['-', '.']).filter(|s| !s.is_empty()).collect();
    let Some(first_num_idx) = parts.iter().position(|p| parse_short_version_num(p).is_some()) else {
        return ((0, 0, 0), date_stamp);
    };

    // 非 claude 模型要求首个 token 即为版本号（如 gpt-5.2、gemini-2.5、grok-4.7），claude 允许 claude-sonnet-4-6
    if first_num_idx != 0 && !trimmed.starts_with("claude-") {
        return ((0, 0, 0), date_stamp);
    }

    let major = parse_short_version_num(parts[first_num_idx]).unwrap_or(0);
    let mut minor = parts
        .get(first_num_idx + 1)
        .and_then(|p| parse_strict_digits(p))
        .unwrap_or(0);
    // xAI 历史上发布的 grok-4.20-0309-* 语义为 4.2（早于 4.5 / 4.6 / 4.7），将其归一化为 (4, 2, 0) 防止错误压过 grok-4.7
    if is_grok && major == 4 && minor == 20 {
        minor = 2;
    }
    let patch = parts
        .get(first_num_idx + 2)
        .and_then(|p| parse_strict_digits(p))
        .unwrap_or(0);

    ((major, minor, patch), date_stamp)
}

fn parse_short_version_num(part: &str) -> Option<u32> {
    let digits = part.strip_suffix('o').unwrap_or(part);
    parse_strict_digits(digits)
}

fn parse_strict_digits(part: &str) -> Option<u32> {
    if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u32>().ok()
}

/// 严格按家族关键词映射 Claude 各档位默认模型及友好展示名：
/// 绝不将 sonnet 回填进 opus/haiku，也绝不将 fable 混入 opus。
fn select_claude_tier_models_with_catalog(
    ranked_candidates: &[String],
    catalog: &[ClaudeCatalogItem],
) -> ClaudeTierModels {
    let pick = |keywords: &[&str]| -> Option<String> {
        ranked_candidates
            .iter()
            .find(|m| {
                let lower = model_basename(m);
                lower
                    .split(['-', '.', '_'])
                    .any(|tok| keywords.iter().any(|kw| tok == *kw))
            })
            .cloned()
    };
    let lookup_name = |model_id: &Option<String>| -> Option<String> {
        let id = model_id.as_deref()?;
        catalog
            .iter()
            .find(|item| item.id.eq_ignore_ascii_case(id))
            .and_then(|item| item.display_name.clone())
    };
    let opus = pick(&["opus"]);
    let sonnet = pick(&["sonnet"]);
    let haiku = pick(&["haiku"]);
    let fable = pick(&["fable"]);
    let opus_name = lookup_name(&opus);
    let sonnet_name = lookup_name(&sonnet);
    let haiku_name = lookup_name(&haiku);
    let fable_name = lookup_name(&fable);
    ClaudeTierModels {
        opus,
        sonnet,
        haiku,
        fable,
        opus_name,
        sonnet_name,
        haiku_name,
        fable_name,
    }
}

fn synthesize_claude_catalog_from_tiers(tiers: &ClaudeTierModels) -> Vec<ClaudeCatalogItem> {
    let mut out = Vec::new();
    for (id_opt, name_opt) in [
        (&tiers.fable, &tiers.fable_name),
        (&tiers.opus, &tiers.opus_name),
        (&tiers.sonnet, &tiers.sonnet_name),
        (&tiers.haiku, &tiers.haiku_name),
    ] {
        if let Some(id) = id_opt.as_deref().filter(|s| !s.trim().is_empty()) {
            if !out.iter().any(|e: &ClaudeCatalogItem| e.id.eq_ignore_ascii_case(id)) {
                out.push(ClaudeCatalogItem {
                    id: id.to_owned(),
                    display_name: name_opt.clone(),
                    description: None,
                });
            }
        }
    }
    out
}

fn sanitize_model_for_log<'a>(name: &'a str, key: &str) -> &'a str {
    if !is_valid_model_name(name)
        || name.contains("//")
        || name.contains(key)
        || name
            .split('/')
            .any(|s| s.to_ascii_lowercase().starts_with("sk-"))
    {
        "[REDACTED_MODEL]"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn plans_mixed_catalog_matching_legacy_gateway_semantics() {
        let catalog = json!({
            "data": [
                { "id": "gpt-5.9", "family": "gpt", "family_name": "GPT", "tools": ["Codex"], "endpoints": ["POST /v1/responses"] },
                { "id": "alias", "model": "vendor/GPT-5.10", "family": "gpt", "tools": ["Codex", "Claude Code"] },
                { "id": "opaque", "family": "gemini", "tools": ["Antigravity CLI"], "created_at": "2024-01-01T00:00:00Z" },
                { "id": "other", "family": "gemini", "tools": ["Claude Code", "Future CLI"] },
                { "id": "claude-a", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gpt-image-1", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-privileged", "protocols": ["responses"], "compatible_engines": ["codex"] }
            ]
        });

        let plan = plan_models_from_catalog(&catalog).unwrap();
        assert_eq!(plan.families, vec!["gpt", "gemini", "claude"]);
        assert!(plan.codex.authorized);
        assert_eq!(plan.codex.preferred_model.as_deref(), Some("vendor/GPT-5.10"));
        assert_eq!(plan.codex.candidate_count, 2); // gpt-image-1 与无 family 的 gpt-privileged 已被过滤

        assert!(plan.claude.authorized);
        assert_eq!(plan.claude.preferred_model.as_deref(), Some("claude-a"));

        assert!(plan.agy.authorized);
        assert_eq!(plan.agy.preferred_model.as_deref(), Some("opaque"));

        assert_eq!(plan.doctor_model.as_deref(), Some("vendor/GPT-5.10"));
        assert_eq!(parse_iso8601_unix_secs("2024-01-01T00:00:00Z"), Some(1_704_067_200));
    }

    #[test]
    fn marks_unauthorized_agents_as_skipped_and_ranks_flagship_models() {
        let catalog = json!({
            "data": [
                { "id": "claude-haiku-4-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-opus-4-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-sonnet-4-5-20250929", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-sonnet-4-6", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gemini-2.0-flash", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gemini-2.5-flash", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gemini-2.5-pro", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gpt-other", "family": "gpt", "tools": ["Other Tool"] }
            ]
        });

        let plan = plan_models_from_catalog(&catalog).unwrap();
        // Codex 未被授权（虽然有 gpt family，但 tools 为 Other Tool）
        assert!(!plan.codex.authorized);
        assert_eq!(plan.codex.preferred_model, None);
        assert_eq!(
            plan.authorized_agents(),
            vec![ComponentId::Claude, ComponentId::Agy]
        );

        // Claude 首选最新 Sonnet 4.6，Gemini 首选 2.5 Pro
        assert_eq!(
            plan.claude.preferred_model.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(plan.agy.preferred_model.as_deref(), Some("gemini-2.5-pro"));
        // gpt-other 仍可作为 Codex Doctor 的 responses 模型兜底
        assert_eq!(plan.doctor_model.as_deref(), Some("gpt-other"));

        // AI 自愈候选链严格按 Codex -> Claude Code -> Antigravity CLI 排序
        let doctors = plan.doctor_candidates();
        assert_eq!(
            doctors.iter().map(|d| d.engine).collect::<Vec<_>>(),
            vec![ComponentId::Codex, ComponentId::Claude, ComponentId::Agy]
        );
        assert_eq!(doctors[0].model, "gpt-other");
        assert_eq!(doctors[1].model, "claude-sonnet-4-6");
        assert_eq!(doctors[2].model, "gemini-2.5-pro");
    }

    #[test]
    fn builds_doctor_candidates_without_codex_for_claude_and_agy_only_keys() {
        let catalog = json!({
            "data": [
                { "id": "claude-sonnet-4-6", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gemini-2.5-pro", "family": "gemini", "tools": ["Antigravity CLI"] }
            ]
        });
        let plan = plan_models_from_catalog(&catalog).unwrap();
        assert_eq!(plan.doctor_model, None);
        assert_eq!(plan.primary_doctor_model(), Some("claude-sonnet-4-6"));
        let doctors = plan.doctor_candidates();
        assert_eq!(
            doctors.iter().map(|d| d.engine).collect::<Vec<_>>(),
            vec![ComponentId::Claude, ComponentId::Agy]
        );
    }

    #[test]
    fn prefers_codex_tuned_flagship_over_mini_or_plain_same_version() {
        let catalog = json!({
            "data": [
                { "id": "gpt-5.4-mini", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-5.2", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-5.2-codex", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-5.3-codex", "family": "gpt", "tools": ["Codex"] }
            ]
        });
        let plan = plan_models_from_catalog(&catalog).unwrap();
        assert_eq!(plan.codex.preferred_model.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(
            plan.codex.candidate_models,
            vec!["gpt-5.3-codex", "gpt-5.2-codex", "gpt-5.2", "gpt-5.4-mini"]
        );
    }

    #[test]
    fn ranks_new_generation_flagship_models_and_maps_claude_tiers() {
        let catalog = json!({
            "data": [
                { "id": "gpt-6.3-luna", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-6.3-terra", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-6.3-sol", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-6.3-astra", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-6.2-astra", "family": "gpt", "tools": ["Codex"] },
                { "id": "claude-haiku-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-opus-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-sonnet-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-fable-5-1", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gemini-4-hydrogen", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gemini-4-neon", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gemini-4-carbon", "family": "gemini", "tools": ["Antigravity CLI"] }
            ]
        });

        let plan = plan_models_from_catalog(&catalog).unwrap();
        assert_eq!(plan.codex.preferred_model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(
            plan.codex.candidate_models,
            vec![
                "gpt-6.3-astra",
                "gpt-6.3-sol",
                "gpt-6.2-astra",
                "gpt-6.3-terra",
                "gpt-6.3-luna"
            ]
        );
        assert_eq!(plan.agy.preferred_model.as_deref(), Some("gemini-4-carbon"));

        let selection = plan.to_agent_selection();
        assert_eq!(selection.codex_model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(selection.codex_models.len(), 5);
        assert_eq!(selection.claude_model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(
            selection.claude_tiers,
            ClaudeTierModels {
                opus: Some("claude-opus-5-5".into()),
                sonnet: Some("claude-sonnet-5-5".into()),
                haiku: Some("claude-haiku-5-5".into()),
                fable: Some("claude-fable-5-1".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn claude_tier_mapping_never_cross_fills_sonnet_or_fable_into_opus() {
        let catalog = json!({
            "data": [
                { "id": "claude-sonnet-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-fable-5-1", "family": "claude", "tools": ["Claude Code"] }
            ]
        });
        let plan = plan_models_from_catalog(&catalog).unwrap();
        let selection = plan.to_agent_selection();
        assert_eq!(
            selection.claude_tiers,
            ClaudeTierModels {
                opus: None,
                sonnet: Some("claude-sonnet-5-5".into()),
                haiku: None,
                fable: Some("claude-fable-5-1".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn applies_curated_probe_models_intersecting_authorized_catalog_and_reordering_candidates() {
        let catalog = json!({
            "data": [
                { "id": "gpt-6.3-luna", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-6.3-sol", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-6.3-astra", "family": "gpt", "tools": ["Codex"] },
                { "id": "gpt-5.2-codex", "family": "gpt", "tools": ["Codex"] },
                { "id": "claude-haiku-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-opus-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "claude-sonnet-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gemini-4-hydrogen", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gemini-4-neon", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "gemini-4-carbon", "family": "gemini", "tools": ["Antigravity CLI"] }
            ]
        });
        let mut plan = plan_models_from_catalog(&catalog).unwrap();
        let curated = ProbeModelsByFamily {
            gpt: vec![
                CuratedProbeModel { id: "gpt-6.3-astra".into(), name: "Astra".into(), tier: "旗舰".into() },
                CuratedProbeModel { id: "gpt-6.3-sol".into(), name: "Sol".into(), tier: "日常".into() },
                CuratedProbeModel { id: "gpt-unauthorized".into(), name: "No".into(), tier: "普通".into() },
                CuratedProbeModel { id: "gpt-6.3-luna".into(), name: "Luna".into(), tier: "普通".into() },
            ],
            claude: vec![
                CuratedProbeModel { id: "claude-opus-5-5".into(), name: "Opus".into(), tier: "旗舰".into() },
                CuratedProbeModel { id: "claude-sonnet-5-5".into(), name: "Sonnet".into(), tier: "日常".into() },
                CuratedProbeModel { id: "claude-haiku-5-5".into(), name: "Haiku".into(), tier: "普通".into() },
            ],
            gemini: vec![
                CuratedProbeModel { id: "gemini-4-carbon".into(), name: "Carbon".into(), tier: "旗舰".into() },
                CuratedProbeModel { id: "gemini-4-neon".into(), name: "Neon".into(), tier: "日常".into() },
                CuratedProbeModel { id: "gemini-4-hydrogen".into(), name: "Hydrogen".into(), tier: "普通".into() },
            ],
            ..Default::default()
        };
        apply_curated_probe_models(&mut plan, &curated);

        assert_eq!(
            plan.codex.probe_models.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["gpt-6.3-astra", "gpt-6.3-sol", "gpt-6.3-luna"]
        );
        assert_eq!(plan.codex.candidate_models[0], "gpt-6.3-astra");
        assert_eq!(plan.codex.candidate_models[1], "gpt-6.3-sol");
        assert_eq!(plan.codex.candidate_models[2], "gpt-6.3-luna");
        assert_eq!(plan.claude.preferred_model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(
            plan.claude.probe_models.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]
        );
        assert_eq!(
            plan.agy.probe_models.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen"]
        );

        let mut site_cfg = InstallerSiteConfig::default();
        site_cfg.codex_remote_catalog_url =
            Some("https://www.token-matrix.com/api/catalog/codex".into());
        let sel = plan.to_agent_selection_with_site(Some(&site_cfg));
        assert_eq!(
            sel.codex_models,
            vec!["gpt-6.3-astra", "gpt-6.3-sol", "gpt-6.3-luna"]
        );
        assert_eq!(
            sel.codex_remote_catalog_url.as_deref(),
            Some("https://www.token-matrix.com/api/catalog/codex")
        );
        assert_eq!(sel.claude_tiers.opus_name.as_deref(), Some("Opus"));
        assert_eq!(sel.claude_tiers.sonnet_name.as_deref(), Some("Sonnet"));
        assert_eq!(sel.claude_tiers.haiku_name.as_deref(), Some("Haiku"));
        assert_eq!(sel.claude_catalog.len(), 3);
        assert_eq!(sel.claude_catalog[0].id, "claude-opus-5-5");
        assert_eq!(sel.claude_catalog[0].display_name.as_deref(), Some("Opus"));
        assert_eq!(sel.claude_catalog[0].description.as_deref(), Some("旗舰"));
    }


    #[test]
    fn distinguishes_quota_exhaustion_and_empty_catalog() {
        assert!(is_quota_exhausted_text(&classify_gateway_error(400, "当前 API Key 额度已用完")));
        assert!(is_quota_exhausted_text(&classify_gateway_error(400, "模型钱包余额不足，请在官网充值后继续使用。")));
        assert!(is_quota_exhausted_text(&classify_gateway_error(402, "")));
        assert!(is_quota_exhausted_text(&classify_gateway_error(403, r#"{"error":{"code":"INSUFFICIENT_BALANCE"}}"#)));
        assert!(is_quota_exhausted_text(&classify_gateway_error(429, r#"{"error":{"type":"insufficient_quota"}}"#)));
        assert!(classify_gateway_error(429, r#"{"error":{"type":"rate_limit_error"}}"#).contains("过于频繁"));
        assert!(classify_gateway_error(403, r#"{"error":{"code":"FORBIDDEN"}}"#).contains("暂无模型访问权限"));
        assert!(classify_gateway_error(401, "").contains("无效"));

        // 订阅配额/时段窗口/系列封顶 429 分类：必须与「模型钱包余额不足」明确区分且使用「订阅」术语
        for sub_body in [
            r#"{"error":{"code":"quota_reached","message":"5 小时内的额度已用完，2 小时后恢复。"}}"#,
            r#"{"error":{"code":"cap_reached","message":"7 天内的 Claude 额度已用完，3 天后恢复。"}}"#,
            r#"{"error":{"code":"quota_renew","message":"本周期的额度已用完，续费后可以继续使用。"}}"#,
            r#"{"error":{"type":"subscription_window_limit","message":"window_5h reached"}}"#,
            r#"{"error":{"code":"family_cap","message":"当前订阅系列封顶已触顶"}}"#,
        ] {
            let classified = classify_gateway_error(429, sub_body);
            assert_eq!(classified, SUBSCRIPTION_QUOTA_LIMIT_MESSAGE, "body={sub_body}");
            assert!(is_subscription_quota_limited_text(&classified));
            assert!(!is_quota_exhausted_text(&classified));
            assert!(!is_quota_exhausted_text(sub_body));
            assert!(classified.contains("订阅"));
            assert!(classified.contains("超额使用"));
            assert!(!classified.contains("套餐"));
        }

        // 模型钱包余额不足绝不被误判为订阅触顶
        assert!(!is_subscription_quota_limited_text("模型钱包余额不足，请在官网充值后继续使用。"));
        assert!(!is_subscription_quota_limited_text(r#"{"error":{"code":"payg_empty"}}"#));
        assert!(!is_subscription_quota_limited_text(r#"{"error":{"type":"rate_limit_error"}}"#));
        assert!(plan_models_from_catalog(&json!({ "data": [] }))
            .unwrap_err()
            .contains("暂未开通可用模型"));
        assert!(plan_models_from_catalog(&json!({
            "data": [{ "id": "gpt-5", "family": "gpt", "tools": ["Other"] }]
        }))
        .unwrap_err()
        .contains("暂未开通可用的编程模型"));
    }

    #[tokio::test]
    async fn authenticates_against_http_gateway_and_redacts_secret_in_logs() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_key = "sk-tm-live-secret-123456";

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let req_lower = req.to_ascii_lowercase();
                let resp = if req_lower.contains("authorization: bearer sk-tm-live-secret-123456") {
                    let body = r#"{"data":[{"id":"gpt-5.2-codex","family":"gpt","tools":["Codex"]}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else if req_lower.contains("authorization: bearer sk-tm-quota-empty-0000") {
                    let body = r#"{"error":{"message":"当前密钥额度已用完"}}"#;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_owned()
                };
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let base = format!("http://{addr}/v1");
        let log = Diagnostics::default();

        let err_401 = verify_key_and_plan_with_base("sk-tm-wrong-key-9999", &base, &log)
            .await
            .unwrap_err();
        assert!(err_401.contains("无效"));

        let err_quota = verify_key_and_plan_with_base("sk-tm-quota-empty-0000", &base, &log)
            .await
            .unwrap_err();
        assert!(is_quota_exhausted_text(&err_quota), "got: {err_quota}");


        let plan = verify_key_and_plan_with_base(valid_key, &base, &log)
            .await
            .unwrap();
        assert!(plan.codex.authorized);
        assert!(!plan.claude.authorized);
        assert!(!plan.agy.authorized);
        assert_eq!(plan.codex.preferred_model.as_deref(), Some("gpt-5.2-codex"));

        let logs = log.snapshot().join("\n");
        assert!(!logs.contains(valid_key));

        server.await.unwrap();
    }

    #[test]
    fn plans_grok_models_with_version_ordering_curated_override_and_unauthorized_skip() {
        // 1. 完整目录：grok-4.7 应领先于 grok-4.6 / grok-4.5 / grok-4.20-0309-reasoning / grok-4-fast
        let catalog = json!({
            "data": [
                { "id": "gpt-6.3-astra", "family": "gpt", "tools": ["Codex CLI"] },
                { "id": "grok-4-fast", "family": "grok", "tools": ["Grok Build"] },
                { "id": "grok-4.20-0309-reasoning", "family": "grok", "tools": ["grok_cli"] },
                { "id": "grok-4.6", "family": "grok", "tools": ["Grok Build"] },
                { "id": "grok-4.7", "family": "grok", "tools": ["Grok Build"] }
            ]
        });
        let mut plan = plan_models_from_catalog(&catalog).unwrap();
        assert!(plan.grok.authorized);
        assert_eq!(plan.grok.preferred_model.as_deref(), Some("grok-4.7"));
        assert_eq!(
            plan.grok.candidate_models,
            vec![
                "grok-4.7",
                "grok-4.6",
                "grok-4.20-0309-reasoning",
                "grok-4-fast",
            ]
        );

        // 2. 未来更高版本 grok-5.0 自动胜出 grok-4.7
        let future_catalog = json!({
            "data": [
                { "id": "grok-4.7", "family": "grok", "tools": ["Grok Build"] },
                { "id": "grok-5.0", "family": "grok", "tools": ["Grok Build"] }
            ]
        });
        let future_plan = plan_models_from_catalog(&future_catalog).unwrap();
        assert_eq!(future_plan.grok.preferred_model.as_deref(), Some("grok-5.0"));

        // 3. 官网动态 probeModels.grok 按权限交集覆写探针与首选排序
        let curated = ProbeModelsByFamily {
            grok: vec![
                CuratedProbeModel {
                    id: "grok-4.6".into(),
                    name: "Grok 4.6".into(),
                    tier: "主力".into(),
                },
                CuratedProbeModel {
                    id: "grok-unauth".into(),
                    name: "Unauth".into(),
                    tier: "旗舰".into(),
                },
                CuratedProbeModel {
                    id: "grok-4.7".into(),
                    name: "Grok 4.7".into(),
                    tier: "旗舰".into(),
                },
            ],
            ..Default::default()
        };
        apply_curated_probe_models(&mut plan, &curated);
        assert_eq!(
            plan.grok.probe_models.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["grok-4.6", "grok-4.7"]
        );
        assert_eq!(plan.grok.preferred_model.as_deref(), Some("grok-4.6"));

        // 4. 仅授权 Codex/Claude 时，Grok 优雅标记 unauthorized=false，不阻塞整体规划
        let no_grok = json!({
            "data": [
                { "id": "gpt-6.3-astra", "family": "gpt", "tools": ["Codex CLI"] },
                { "id": "claude-sonnet-5-5", "family": "claude", "tools": ["Claude Code"] }
            ]
        });
        let no_grok_plan = plan_models_from_catalog(&no_grok).unwrap();
        assert!(no_grok_plan.codex.authorized);
        assert!(no_grok_plan.claude.authorized);
        assert!(!no_grok_plan.grok.authorized);
        assert!(no_grok_plan.grok.preferred_model.is_none());
    }
}
