//! 单工具按需发现与一步直出执行器。只用本机配置的网关，不接受目录或模型传入的请求地址。
use super::*;
use reqwest::blocking::{RequestBuilder, Response};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{Read, Seek};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MIB: usize = 1024 * 1024;
const MAX_REQUEST: usize = 32 * MIB;
const MAX_RESULT: u64 = 512 * MIB as u64;
const MAX_SESSION: usize = 48 * MIB;
const QUOTE_TTL: Duration = Duration::from_secs(300);
const DEFAULT_CONFIRM_THRESHOLD_E4: u64 = 100_000; // ¥10.00
const DEFAULT_EXTENDED_FAST_POLL_MS: u64 = 2_000;
const DEFAULT_EXTENDED_SLOW_POLL_MS: u64 = 4_000;
const QUOTE_PATH: &str = "/api/v1/media/quote";
const NOT_LISTED: &str = "模型未上架或目录不可用，请重新 list。";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Run {
        model: Option<String>,
        kind: Option<String>,
        #[serde(default)]
        params: Map<String, Value>,
        output_dir: Option<PathBuf>,
    },
    List {
        kind: Option<String>,
        page: Option<u32>,
    },
    Spec {
        model: String,
    },
    Quote {
        model: String,
        params: Map<String, Value>,
    },
    Submit {
        quote_id: String,
        confirmed_cny: String,
        output_dir: Option<PathBuf>,
    },
    Task {
        kind: Option<String>,
        model: Option<String>,
        task_id: Option<String>,
        quote_id: Option<String>,
        output_dir: Option<PathBuf>,
    },
}

#[derive(Default)]
pub(super) struct Session {
    quotes: RefCell<VecDeque<Quote>>,
    listing: Cell<Option<[u8; 32]>>,
}

struct Quote {
    id: String,
    owner: [u8; 32],
    model: String,
    kind: String,
    amount_e4: u64,
    body: Vec<u8>,
    wait: bool,
    output_dir: Option<PathBuf>,
    expires: Instant,
}

impl Session {
    fn remember(&self, quote: Quote) {
        let mut quotes = self.quotes.borrow_mut();
        quotes.retain(|q| q.id != quote.id);
        while quotes.len() >= 4
            || quotes.iter().map(|q| q.body.len()).sum::<usize>() + quote.body.len() > MAX_SESSION
        {
            quotes.pop_front();
        }
        quotes.push_back(quote);
    }

    fn forget(&self, quote_id: &str) {
        self.quotes.borrow_mut().retain(|q| q.id != quote_id);
    }
}

fn price_e4(amount: &str) -> Result<u64, String> {
    let bad = "人民币金额须为正数，最多四位小数。";
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
    if whole.is_empty()
        || amount.ends_with('.')
        || whole.len() > 15
        || fraction.len() > 4
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(bad.into());
    }
    format!("{whole}{fraction:0<4}")
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| bad.into())
}

fn format_cny_e4(e4: u64) -> String {
    format!("{}.{:04}", e4 / 10_000, e4 % 10_000)
}

fn parse_threshold_cny(val: &Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|v| v.is_finite() && (0.0..=10_000.0).contains(v))
}

fn confirm_threshold_e4(catalog: &MediaCatalog) -> u64 {
    catalog
        .confirm_threshold_cny
        .filter(|v| v.is_finite() && (0.0..=10_000.0).contains(v))
        .map(|v| (v * 10_000.0).round() as u64)
        .unwrap_or(DEFAULT_CONFIRM_THRESHOLD_E4)
}

fn valid_id(value: &str, prefix: &str, digits: usize) -> bool {
    value.strip_prefix(prefix).is_some_and(|s| {
        s.len() == digits
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn route(kind: &str) -> Result<&'static str, String> {
    match kind {
        "image" => Ok("/api/v1/media/images"),
        "video" => Ok("/api/v1/media/videos"),
        "audio" => Ok("/api/v1/media/audio/speech"),
        "3d" => Ok("/api/v1/media/3d/generations"),
        "enhance" => Ok("/api/v1/media/enhance"),
        _ => Err("请从 list 返回的类别中选择。".into()),
    }
}

// Only a successful current-account response from the configured gateway can
// authorize a quoted model. Map only the documented public fields.
fn authorized_item(raw: &Value) -> Option<MediaModelItem> {
    let id = raw["id"].as_str()?.strip_prefix("xj-")?;
    let kind = raw["kind"].as_str()?;
    let capability = match kind {
        "audio" => "speech",
        "3d" => "model3d",
        other => other,
    };
    // The account gateway is the sole retail price authority. Unsupported
    // billing pairs, including open-ended per-second enhancement, stay hidden.
    match (kind, raw["unit"].as_str()?) {
        ("image", "per_image")
        | ("video", "per_second")
        | ("audio", "per_100_chars" | "per_request")
        | ("3d", "per_item") => {}
        ("enhance", "per_request") if raw["x_spec"]["enhance"]["media_kind"] == "image" => {}
        _ => return None,
    }
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        || raw["family"] != "xj"
        || raw["sellable"] != true
        || raw["enabled"] == false
        || raw["default_wallet_only"] != true
        || raw["estimated"] != false
        || raw["x_spec"]["capability"] != capability
        || raw["x_capability"] != capability
        || raw["endpoints"]["quote"] != QUOTE_PATH
        || raw["endpoints"]["generate"] != route(kind).ok()?
    {
        return None;
    }
    let item: MediaModelItem = serde_json::from_value(json!({
        "model":raw["id"], "kind":kind, "family":"xj", "walletOnly":true,
        "unit":raw["unit"], "priceCny":raw["price_cny"], "tiersCny":raw["tiers_cny"],
        "x_spec":raw["x_spec"], "estimated":false, "displayOrder":raw["display_order"],
        "operations":raw["operations"], "endpoints":raw["endpoints"],
        "default": raw.get("default").and_then(Value::as_bool).unwrap_or(false)
    }))
    .ok()?;
    let valid_price = |v: &f64| (0.0001..=1000.0).contains(v);
    let valid = match (&item.price_cny, &item.tiers_cny) {
        (Some(p), None) => valid_price(p),
        (None, Some(t)) => !t.is_empty() && t.values().all(valid_price),
        _ => false,
    };
    valid.then_some(item)
}

fn visible(catalog: &MediaCatalog, item: &MediaModelItem) -> bool {
    if !item.enabled || check_policy_for_kind(catalog, &item.kind).is_err() {
        return false;
    }
    if item.requires_quote() {
        return item.model.starts_with("xj-")
            && item.endpoints.get("quote") == Some(QUOTE_PATH)
            && route(&item.kind).is_ok_and(|path| item.endpoints.get("generate") == Some(path));
    }
    matches!(item.kind.as_str(), "image" | "video" | "audio" | "3d")
}

fn listed<'a>(catalog: &'a MediaCatalog, id: &str) -> Result<&'a MediaModelItem, String> {
    catalog
        .items
        .iter()
        .find(|m| m.model == id && visible(catalog, m))
        .or_else(|| {
            if crate::catalog::reserved_model(id) {
                None
            } else {
                catalog
                    .items
                    .iter()
                    .find(|m| m.model.eq_ignore_ascii_case(id) && visible(catalog, m))
            }
        })
        .ok_or_else(|| NOT_LISTED.into())
}

fn list(g: &Gateway, session: &Session, kind: Option<String>, page: u32) -> Result<Value, String> {
    const PAGE: usize = 8;
    if let Some(k) = &kind {
        route(k)?;
    }
    let start = page.checked_sub(1).ok_or("页码从 1 开始。")? as usize;
    // 每次都重新鉴权和合并。仅保留当前分页的摘要，读取失败或列表变化即作废。
    let previous = session.listing.take();
    let catalog = g
        .list_catalog()
        .map_err(|_| "目录不可用，请稍后从第 1 页重新 list。")?;
    let models: Vec<_> = catalog
        .items
        .iter()
        .filter(|m| kind.as_ref().is_none_or(|k| *k == m.kind) && visible(&catalog, m))
        .collect();
    let mut digest = Sha256::new().chain_update(g.owner().unwrap_or_default());
    let context = [
        g.creds.gateway_base_url.as_str(),
        g.creds.site_url.as_str(),
        kind.as_deref().unwrap_or_default(),
    ];
    let ordered = models
        .iter()
        .flat_map(|m| [m.model.as_str(), m.kind.as_str()]);
    for field in context.into_iter().chain(ordered) {
        digest.update((field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    let current = digest.finalize().into();
    if page > 1 && previous != Some(current) {
        return Err("目录、账号或筛选条件已变化，或尚未查询首页。请从第 1 页重新 list。".into());
    }
    session.listing.set(Some(current));
    let rows: Vec<_> = models
        .iter()
        .skip(start.saturating_mul(PAGE))
        .take(PAGE)
        .map(|m| {
            let min = m
                .tiers_cny
                .iter()
                .flat_map(|tiers| tiers.values().copied())
                .chain(m.price_cny)
                .reduce(f64::min);
            json!([m.model, m.kind, min, m.unit])
        })
        .collect();
    let mut result =
        json!({"columns":["model","kind","from_cny","unit"],"models":rows,"count":models.len()});
    if (start + 1).saturating_mul(PAGE) < models.len() {
        result["next_page"] = json!(page + 1);
    }
    Ok(result)
}

fn fields(item: &MediaModelItem) -> &'static str {
    match (item.requires_quote(), item.kind.as_str()) {
        (true, "image") => "prompt image n resolution aspect_ratio output_format quality",
        (true, "video") => "prompt image media seconds resolution aspect_ratio output_format",
        (true, "audio") => "input voice output_format",
        (true, "3d") => "prompt image views mesh_quality texture_quality output_format",
        (true, "enhance") => "operation image source_url target_resolution output_format",
        (false, "image") => {
            "prompt images mask_path size n resolution aspect_ratio operation output_path extra_params"
        }
        (false, "video") => {
            "prompt image end_image video reference_images duration resolution aspect_ratio operation generate_audio output_path extra_params"
        }
        (false, "audio") => "text prompt voice speed response_format operation output_path extra_params",
        (false, "3d") => "prompt images tier format operation output_path extra_params",
        _ => "",
    }
}

fn spec(item: &MediaModelItem) -> Value {
    let mut value = json!({
        "model":item.model,"kind":item.kind,"operations":item.operations,
        "unit":item.unit,"price_cny":item.price_cny,"tiers_cny":item.tiers_cny,
        "wallet_only":item.wallet_only,"estimated":item.estimated.unwrap_or(!item.requires_quote()),
        "params":fields(item),"x_spec":item.x_spec,"hint":item.extra_hint,
        "spec":item.spec,
    });
    if item.kind == "video" && !item.requires_quote() {
        value["duration"] = json!({"min":item.min_duration_seconds,"max":item.max_duration_seconds,"default":item.default_duration_seconds});
    }
    if item.kind != "audio" {
        value["references"] = json!("支持本地路径（如 /path/a.png、~/a.png）、file://、https:// 或 data: URI。");
    }
    if item.requires_quote() {
        value["input"] = json!(match item.kind.as_str() {
            "image" => "prompt 必填。image/images 接受单图或数组，n 为张数。",
            "video" =>
                "prompt 或参考素材。resolution 选档，seconds/duration 须符合 durations，media 为 [{type,url}]。",
            "audio" if item.unit == "per_100_chars" =>
                "input/text 为配音文本，voice 可选。每 100 个 Unicode 字符计一份，不足一份按一份。",
            "audio" => "input/text 为配音文本，voice 可选。按次计费。",
            "3d" if value["x_spec"]["model3d"]["requires_multi_view"] == true =>
                "须提供参考图，views 按前后左右上下顺序传数组。分档键为 mesh_quality 和 texture_quality 以下划线连接。",
            "3d" if value["x_spec"]["model3d"]["text_mode_base_texture_only"] == true =>
                "分档键为 texture_quality。纯文生只支持 none，其他档位需参考图。",
            "3d" => "prompt 或参考图。若有分档，按 texture_quality 选择。",
            _ => "image 或 source_url 传入一张图，有分档时用 target_resolution。",
        });
    }
    if !item.requires_quote() {
        value["billing"] = json!("经典接口按目录估算，图片免确认；非图片超确认阈值时需用户确认。");
    }
    value.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    value
}

// 禁止跨站跳转。任务、报价和下载路径均由本地常量和规范化 ID 生成。
pub(super) fn classic_catalog(creds: &ResolvedCredentials) -> Result<MediaCatalog, String> {
    Gateway::new(creds)?.classics()
}

struct Gateway<'a> {
    creds: &'a ResolvedCredentials,
    client: Client,
}

impl<'a> Gateway<'a> {
    fn new(creds: &'a ResolvedCredentials) -> Result<Self, String> {
        for address in [&creds.gateway_base_url, &creds.site_url] {
            let url = reqwest::Url::parse(address).map_err(|_| "网关地址无效。")?;
            if (url.scheme() != "https" && !(url.scheme() == "http" && is_loopback_url(address)))
                || url.path() != "/"
                || url.fragment().is_some()
                || url.query().is_some()
                || url.password().is_some()
                || !url.username().is_empty()
            {
                return Err("请使用本机已配置的 HTTPS 网关。".into());
            }
        }
        let mut builder = Client::builder()
            .user_agent(format!("tm-media/{}", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30));
        if is_loopback_url(&creds.gateway_base_url) || is_loopback_url(&creds.site_url) {
            builder = builder.no_proxy();
        }
        Ok(Self {
            creds,
            client: builder.build().map_err(|_| "网络初始化失败。")?,
        })
    }

    fn owner(&self) -> Result<[u8; 32], String> {
        Ok(Sha256::new()
            .chain_update(&self.creds.gateway_base_url)
            .chain_update([0])
            .chain_update(self.creds.api_key_required()?)
            .finalize()
            .into())
    }

    fn classics(&self) -> Result<MediaCatalog, String> {
        let url = format!("{}/api/media-pricing", self.creds.site_url);
        crate::catalog::fetch_pricing_endpoint(&self.client, &url).map_err(|_| NOT_LISTED.into())
    }

    fn authorized(&self) -> Result<MediaCatalog, String> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        let req = self
            .request(reqwest::Method::GET, "/api/v1/media/models", "list")?
            .header("Cache-Control", "no-store");
        let resp = response(req).map_err(|_| NOT_LISTED)?;
        if resp.status().as_u16() != 200 {
            return Err(NOT_LISTED.into());
        }
        let mut buf = Vec::new();
        resp.take(LIMIT + 1)
            .read_to_end(&mut buf)
            .map_err(|_| NOT_LISTED)?;
        if buf.len() as u64 > LIMIT {
            return Err(NOT_LISTED.into());
        }
        let reply: Value = serde_json::from_slice(&buf).map_err(|_| NOT_LISTED)?;
        let rows = reply["data"].as_array().ok_or(NOT_LISTED)?;
        let confirm_threshold_cny = parse_threshold_cny(&reply["confirm_threshold_cny"])
            .or_else(|| parse_threshold_cny(&reply["confirmThresholdCny"]));
        let mut out = MediaCatalog {
            allow_images: true,
            allow_videos: true,
            allow_audio: true,
            allow_3d: true,
            allow_enhance: true,
            confirm_threshold_cny,
            source: "gateway".into(),
            items: vec![],
            schema_version: None,
            api_base_url: None,
            mcp: None,
            pricing_note: None,
        };
        out.items.extend(rows.iter().filter_map(authorized_item));
        Ok(out)
    }

    fn catalog_for(&self, model: &str) -> Result<MediaCatalog, String> {
        if crate::catalog::reserved_model(model) {
            self.authorized().map_err(|_| NOT_LISTED.into())
        } else {
            self.classics()
        }
    }

    // Keep each feed's declared order when no explicit rank is available.
    // Filter the classic gates before union. The combined result is never cached.
    fn list_catalog(&self) -> Result<MediaCatalog, String> {
        let classics = self.classics();
        let Ok(account) = self.authorized() else {
            return classics;
        };
        Ok(match classics {
            Ok(public) => merge_catalogs(&public, &account),
            Err(_) => account,
        })
    }

    fn request(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        op: &str,
    ) -> Result<RequestBuilder, String> {
        let base = &self.creds.gateway_base_url;
        let url = format!("{base}{endpoint}");
        let req = self
            .client
            .request(method, &url)
            .bearer_auth(self.creds.api_key_required()?);
        Ok(attach_mcp_headers(req, &url, base, "media", op))
    }

    fn post(&self, path: &str, body: &[u8], quote_id: Option<&str>) -> Result<Response, String> {
        let mut req = self
            .request(
                reqwest::Method::POST,
                path,
                if quote_id.is_some() {
                    "submit"
                } else {
                    "quote"
                },
            )?
            .header("Content-Type", "application/json")
            .body(body.to_owned());
        if let Some(id) = quote_id {
            req = req
                .timeout(Duration::from_secs(110))
                .header("X-Media-Quote-Id", id)
                .header("X-Client-Request-Id", id);
        }
        req.send().map_err(|_| "网关未响应或请求超时".into())
    }
}

fn response(req: RequestBuilder) -> Result<Response, String> {
    check_response(req.send().map_err(|_| "网关未响应。")?)
}

fn check_response(resp: Response) -> Result<Response, String> {
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let reason = match status {
            400 | 422 => "按 spec 检查输入参数",
            401 | 403 => "请检查安装助手的登录账号及授权",
            402 => "钱包余额不足",
            404 => "未找到模型或任务，请核实账号及编号",
            409 => "任务尚未就绪或提交内容与报价不符",
            410 => "报价或成品已过期",
            413 => "请求素材过大",
            429 => "请求过于频繁，请稍后再查",
            _ => "服务暂不可用",
        };
        return Err(format!("HTTP {status} {reason}。"));
    }
    Ok(resp)
}

fn format_definite_http_error(status: u16, detail: Option<&str>, api_key: Option<&str>) -> String {
    let clean = detail
        .map(|d| sanitize_upstream_detail(d, api_key))
        .filter(|s| !s.is_empty());
    match status {
        400 | 422 => match clean {
            Some(msg) => {
                format!("请求被拒（未扣费，HTTP {status}）：{msg}。可调整提示词、参数或参考图片后重试。")
            }
            None => format!(
                "请求参数或内容不符合要求（未扣费，HTTP {status}），请按 spec 调整提示词、参数或图片后重试。"
            ),
        },
        401 => "认证失败（未扣费，HTTP 401），请检查安装助手中的 Token Matrix 登录状态。".into(),
        402 => match clean {
            Some(msg) => format!("钱包余额不足（未扣费，HTTP 402）：{msg}。请充值后重试。"),
            None => "钱包余额不足（未扣费，HTTP 402），请充值后重试。".into(),
        },
        403 => match clean {
            Some(msg) => {
                format!("请求被拒绝（未扣费，HTTP 403）：{msg}。请检查账号权限或更换可用模型后重试。")
            }
            None => "当前账号无权调用或被安全策略拦截（未扣费，HTTP 403），请检查账号权限、调整内容或更换模型后重试。".into(),
        },
        404 => "模型或接口不可用（未扣费，HTTP 404），请先用 list 查看当前可用模型。".into(),
        413 => "上传素材过大（未扣费，HTTP 413），请压缩图片或减少参考图数量后重试。".into(),
        429 => "请求过于频繁（未扣费，HTTP 429），请稍后重试。".into(),
        _ => format!("请求失败（HTTP {status}）。"),
    }
}

fn format_uncertain_error(
    reason: &str,
    quote_id: Option<&str>,
    task_id: Option<&str>,
) -> String {
    let check_hint = match (task_id, quote_id) {
        (Some(tid), _) => format!("请先用 task(task_id=\"{tid}\") 核实"),
        (None, Some(qid)) => format!("请先用 task(quote_id=\"{qid}\") 核实"),
        (None, None) => "请先用 task 核实".to_string(),
    };
    format!("{reason}，结果未确认，{check_hint}，勿盲目重投。")
}

fn format_classic_call_error(err: MediaCallError, api_key: Option<&str>) -> String {
    match err {
        MediaCallError::LocalRejected(msg) => {
            let clean = sanitize_upstream_detail(&msg, api_key);
            format!("参数或本地素材校验未通过（未扣费）：{clean}")
        }
        MediaCallError::HttpRejected { status, detail, .. } => {
            format_definite_http_error(status, detail.as_deref(), api_key)
        }
        MediaCallError::TaskFailed {
            request_id, detail, ..
        } => {
            let clean = sanitize_upstream_detail(&detail, api_key);
            format!("任务执行失败（classic:{request_id}）：{clean}。可调整提示词或参数后重试。")
        }
        MediaCallError::Uncertain {
            status, request_id, ..
        } => {
            let reason = match status {
                Some(code) => format!("上游服务异常（HTTP {code}）"),
                None => "网络中断或请求超时".to_string(),
            };
            let tid = request_id.map(|id| format!("classic:{id}"));
            format_uncertain_error(&reason, None, tid.as_deref())
        }
    }
}

fn read_response_body_limited(resp: Response, limit: u64) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    resp.take(limit)
        .read_to_end(&mut buf)
        .map_err(|_| "读取网关响应失败".to_string())?;
    Ok(buf)
}

fn response_json(req: RequestBuilder) -> Result<Value, String> {
    read_json(response(req)?)
}

fn read_json(resp: Response) -> Result<Value, String> {
    serde_json::from_reader(resp.take(64 * 1024)).map_err(|_| "网关返回的数据无效。".into())
}

fn is_allowed_input_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "webp" | "mp4" | "mov" | "webm" | "mp3" | "wav" | "m4a" | "ogg"
    )
}

// 校验并准备媒体引用。拒绝符号链接、UNC 路径、特殊文件和伪装成媒体的文本。
// 仅对需要内联 JSON 的扩展模型（inline_data_url == true）将本地文件编码为 data: URI；
// 经典模型保留解析后的本地文件路径，供 media.rs 走 multipart/form-data。
fn prepare_ref(
    field: &mut Value,
    remaining: &mut usize,
    inline_data_url: bool,
) -> Result<(), String> {
    if let Some(items) = field.as_array_mut() {
        for item in items {
            prepare_ref(item, remaining, inline_data_url)?;
        }
        return Ok(());
    }
    let raw = field
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("素材须为本地路径、file://、HTTPS 链接或 data: URI。")?;
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("https://") {
        *field = Value::String(raw.to_string());
        return Ok(());
    }
    if lower.starts_with("data:") {
        let err = "data: URI 须为有效且在 32 MiB 限制内的 base64 媒体数据。";
        let Some(rest) = raw
            .strip_prefix("data:")
            .or_else(|| raw.get(5..))
            .filter(|_| lower.starts_with("data:"))
        else {
            return Err(err.into());
        };
        let Some((meta, payload)) = rest.split_once(";base64,") else {
            return Err(err.into());
        };
        let approx_decoded = (payload.len() / 4).saturating_mul(3);
        if approx_decoded > *remaining + 16 {
            return Err(err.into());
        }
        let bytes = BASE64_STANDARD.decode(payload.trim()).map_err(|_| err)?;
        if bytes.is_empty() || bytes.len() > *remaining {
            return Err(err.into());
        }
        let mime_hint = meta.trim();
        let (ext, _) = detect_media_format(
            &bytes,
            if mime_hint.is_empty() {
                None
            } else {
                Some(mime_hint)
            },
            None,
            None,
            None,
        );
        if !is_allowed_input_ext(ext) {
            return Err(err.into());
        }
        *remaining -= bytes.len();
        *field = Value::String(raw.to_string());
        return Ok(());
    }

    let path = resolve_local_path_ref(raw)?;
    let err = "只支持有效且经授权的本地媒体文件，内联请求总大小上限 32 MiB。";
    let raw_path = path.to_string_lossy();
    if raw_path.starts_with("//") || raw_path.starts_with(r"\\") {
        return Err(err.into());
    }
    let meta = fs::symlink_metadata(&path).map_err(|_| err)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > *remaining as u64 {
        return Err(err.into());
    }
    let mut bytes = Vec::new();
    File::open(&path)
        .map_err(|_| err)?
        .take(*remaining as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| err)?;
    let (ext, mime) = detect_media_format(&bytes, None, None, None, None);
    if bytes.len() > *remaining || !is_allowed_input_ext(ext) {
        return Err(err.into());
    }
    *remaining -= bytes.len();
    if inline_data_url {
        *field = Value::String(file_to_data_url(&bytes, mime));
    } else {
        *field = Value::String(path.to_string_lossy().into_owned());
    }
    Ok(())
}

fn take_string_or_array(map: &mut Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let Some(val) = map.remove(key) else {
        return Ok(Vec::new());
    };
    match val {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![trimmed.to_string()])
            }
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("参数 '{key}' 须为非空字符串或字符串数组。"))?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        _ => Err(format!("参数 '{key}' 须为字符串或字符串数组。")),
    }
}

fn take_single_string(map: &mut Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    let vals = take_string_or_array(map, key)?;
    if vals.len() > 1 {
        return Err(format!("参数 '{key}' 仅接受单个值。"));
    }
    Ok(vals.into_iter().next())
}

fn move_key_if_missing(map: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(val) = map.remove(from)
        && !val.is_null()
        && !map.contains_key(to)
    {
        map.insert(to.to_string(), val);
    }
}

fn push_extra_param(map: &mut Map<String, Value>, key: &str, val: Value) -> Result<(), String> {
    if val.is_null() {
        return Ok(());
    }
    let entry = map
        .entry("extra_params".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let obj = entry
        .as_object_mut()
        .ok_or_else(|| "参数 'extra_params' 须为 JSON 对象。".to_string())?;
    obj.entry(key.to_string()).or_insert(val);
    Ok(())
}

struct NormalizedParams {
    params: Map<String, Value>,
    wait: bool,
    output_dir_override: Option<PathBuf>,
}

fn normalize_params(
    item: &MediaModelItem,
    mut params: Map<String, Value>,
) -> Result<NormalizedParams, String> {
    // 提取通用执行控制参数，不透传给扩展报价/提交 JSON。
    let wait = match params.remove("wait") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => b,
        Some(_) => return Err("参数 'wait' 须为布尔值。".into()),
    };
    let output_dir_override = match params.remove("output_dir") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
        Some(Value::String(_)) => None,
        Some(_) => return Err("参数 'output_dir' 须为目录路径字符串。".into()),
    };

    match (item.requires_quote(), item.kind.as_str()) {
        (true, "image") => {
            let mut refs = Vec::new();
            for key in [
                "image",
                "images",
                "image_path",
                "image_paths",
                "image_url",
                "image_urls",
            ] {
                refs.extend(take_string_or_array(&mut params, key)?);
            }
            if refs.len() == 1 {
                params.insert("image".into(), Value::String(refs.pop().unwrap()));
            } else if refs.len() > 1 {
                params.insert(
                    "image".into(),
                    Value::Array(refs.into_iter().map(Value::String).collect()),
                );
            }
            if let Some(Value::String(sz)) = params.remove("size")
                && !params.contains_key("resolution")
            {
                let trimmed = sz.trim();
                if !trimmed.is_empty() {
                    let mapped = item
                        .tiers_cny
                        .as_ref()
                        .and_then(|tiers| {
                            tiers
                                .keys()
                                .find(|k| k.eq_ignore_ascii_case(trimmed))
                                .cloned()
                                .or_else(|| {
                                    crate::catalog::normalize_size_to_k_tier(trimmed).and_then(
                                        |k_tier| {
                                            tiers
                                                .keys()
                                                .find(|k| k.eq_ignore_ascii_case(k_tier))
                                                .cloned()
                                        },
                                    )
                                })
                        })
                        .unwrap_or_else(|| trimmed.to_string());
                    params.insert("resolution".into(), Value::String(mapped));
                }
            }
            move_key_if_missing(&mut params, "format", "output_format");
            if let Some(Value::String(op)) = params.get("operation") {
                let norm = normalize_image_operation(op);
                if matches!(norm.as_str(), "text_to_image" | "image_to_image") {
                    params.remove("operation");
                }
            }
            if let Some(Value::String(rf)) = params.get("response_format")
                && matches!(rf.trim().to_ascii_lowercase().as_str(), "b64_json" | "url")
            {
                params.remove("response_format");
            }
        }
        (false, "image") => {
            let mut refs = Vec::new();
            for key in [
                "image",
                "images",
                "image_path",
                "image_paths",
                "image_url",
                "image_urls",
            ] {
                refs.extend(take_string_or_array(&mut params, key)?);
            }
            if !refs.is_empty() {
                params.insert(
                    "images".into(),
                    Value::Array(refs.into_iter().map(Value::String).collect()),
                );
            }
            if let Some(mask) = take_single_string(&mut params, "mask")?
                && !params.contains_key("mask_path")
            {
                params.insert("mask_path".into(), Value::String(mask));
            }
            if let Some(Value::String(op)) = params.get("operation").cloned() {
                params.insert("operation".into(), Value::String(normalize_image_operation(&op)));
            }
            move_key_if_missing(&mut params, "format", "output_format");
            for extra_key in [
                "quality",
                "output_format",
                "background",
                "style",
                "moderation",
                "input_fidelity",
            ] {
                if let Some(v) = params.remove(extra_key) {
                    push_extra_param(&mut params, extra_key, v)?;
                }
            }
        }
        (true, "video") => {
            move_key_if_missing(&mut params, "duration", "seconds");
            move_key_if_missing(&mut params, "format", "output_format");
            let mut imgs = Vec::new();
            for key in [
                "image",
                "images",
                "image_path",
                "image_paths",
                "image_url",
                "image_urls",
            ] {
                imgs.extend(take_string_or_array(&mut params, key)?);
            }
            let mut end_imgs = Vec::new();
            for key in ["end_image", "end_image_path", "end_image_url"] {
                end_imgs.extend(take_string_or_array(&mut params, key)?);
            }
            let mut ref_imgs = Vec::new();
            for key in [
                "reference_images",
                "reference_image_paths",
                "reference_image_urls",
            ] {
                ref_imgs.extend(take_string_or_array(&mut params, key)?);
            }
            let mut vids = Vec::new();
            for key in ["video", "video_path", "video_url"] {
                vids.extend(take_string_or_array(&mut params, key)?);
            }

            let has_media_field = params.contains_key("media");
            let needs_media_array =
                has_media_field || !end_imgs.is_empty() || !ref_imgs.is_empty() || !vids.is_empty() || imgs.len() > 1;
            if needs_media_array {
                let mut media_arr = match params.remove("media") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(arr)) => arr,
                    Some(_) => return Err("media 需要数组。".into()),
                };
                for u in imgs.into_iter().chain(end_imgs).chain(ref_imgs) {
                    media_arr.push(json!({"type": "image", "url": u}));
                }
                for u in vids {
                    media_arr.push(json!({"type": "video", "url": u}));
                }
                if !media_arr.is_empty() {
                    params.insert("media".into(), Value::Array(media_arr));
                }
            } else if let Some(single) = imgs.into_iter().next() {
                params.insert("image".into(), Value::String(single));
            }
            if let Some(Value::String(op)) = params.get("operation") {
                let norm = normalize_video_operation(op);
                if matches!(
                    norm.as_str(),
                    "text_to_video"
                        | "image_to_video"
                        | "first_last_frame_to_video"
                        | "video_to_video"
                ) {
                    params.remove("operation");
                }
            }
        }
        (false, "video") => {
            move_key_if_missing(&mut params, "seconds", "duration");
            if let Some(Value::String(op)) = params.get("operation").cloned() {
                params.insert("operation".into(), Value::String(normalize_video_operation(&op)));
            }
            let is_flf = params
                .get("operation")
                .and_then(Value::as_str)
                .is_some_and(|op| op.eq_ignore_ascii_case("first_last_frame_to_video"));

            let mut primary_img = take_single_string(&mut params, "image_path")?
                .or(take_single_string(&mut params, "image_url")?);
            let mut end_img = take_single_string(&mut params, "end_image")?
                .or(take_single_string(&mut params, "end_image_path")?)
                .or(take_single_string(&mut params, "end_image_url")?);
            let mut primary_vid = take_single_string(&mut params, "video")?
                .or(take_single_string(&mut params, "video_path")?)
                .or(take_single_string(&mut params, "video_url")?);
            let mut ref_imgs = Vec::new();
            for key in [
                "reference_images",
                "reference_image_paths",
                "reference_image_urls",
            ] {
                ref_imgs.extend(take_string_or_array(&mut params, key)?);
            }
            let mut incoming_imgs = Vec::new();
            incoming_imgs.extend(take_string_or_array(&mut params, "image")?);
            incoming_imgs.extend(take_string_or_array(&mut params, "images")?);

            if let Some(media_val) = params.remove("media")
                && !media_val.is_null()
            {
                let items = media_val
                    .as_array()
                    .ok_or_else(|| "media 需要数组。".to_string())?;
                for entry in items {
                    let url = entry
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "media 缺少 url。".to_string())?
                        .to_string();
                    let kind_str = entry
                        .get("type")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_else(|| "image".to_string());
                    match kind_str.as_str() {
                        "video" => {
                            if primary_vid.is_none() {
                                primary_vid = Some(url);
                            }
                        }
                        "end_image" | "last_frame" => {
                            if end_img.is_none() {
                                end_img = Some(url);
                            }
                        }
                        _ => incoming_imgs.push(url),
                    }
                }
            }

            for img in incoming_imgs {
                if primary_img.is_none() {
                    primary_img = Some(img);
                } else if is_flf && end_img.is_none() {
                    end_img = Some(img);
                } else {
                    ref_imgs.push(img);
                }
            }

            if let Some(img) = primary_img {
                params.insert("image".into(), Value::String(img));
            }
            if let Some(img) = end_img {
                params.insert("end_image".into(), Value::String(img));
            }
            if let Some(vid) = primary_vid {
                params.insert("video".into(), Value::String(vid));
            }
            if !ref_imgs.is_empty() {
                params.insert(
                    "reference_images".into(),
                    Value::Array(ref_imgs.into_iter().map(Value::String).collect()),
                );
            }
        }
        (true, "audio") => {
            move_key_if_missing(&mut params, "text", "input");
            move_key_if_missing(&mut params, "prompt", "input");
            move_key_if_missing(&mut params, "format", "output_format");
            move_key_if_missing(&mut params, "response_format", "output_format");
            if let Some(Value::String(op)) = params.get("operation") {
                let norm = normalize_audio_operation(op);
                if matches!(norm.as_str(), "text_to_speech" | "text_to_audio") {
                    params.remove("operation");
                }
            }
        }
        (false, "audio") => {
            move_key_if_missing(&mut params, "input", "text");
            move_key_if_missing(&mut params, "output_format", "response_format");
            move_key_if_missing(&mut params, "format", "response_format");
            if let Some(Value::String(op)) = params.get("operation").cloned() {
                params.insert("operation".into(), Value::String(normalize_audio_operation(&op)));
            }
        }
        (true, "3d") => {
            move_key_if_missing(&mut params, "format", "output_format");
            move_key_if_missing(&mut params, "tier", "texture_quality");
            let mut extra_imgs = Vec::new();
            for key in [
                "images",
                "image_path",
                "image_paths",
                "image_url",
                "image_urls",
            ] {
                extra_imgs.extend(take_string_or_array(&mut params, key)?);
            }
            if !extra_imgs.is_empty() {
                let requires_mv = item
                    .x_spec
                    .as_ref()
                    .is_some_and(|s| s["model3d"]["requires_multi_view"] == true);
                if requires_mv || extra_imgs.len() > 1 {
                    if !params.contains_key("views") {
                        params.insert(
                            "views".into(),
                            Value::Array(extra_imgs.into_iter().map(Value::String).collect()),
                        );
                    }
                } else if !params.contains_key("image") {
                    params.insert("image".into(), Value::String(extra_imgs.pop().unwrap()));
                }
            }
            if let Some(Value::String(op)) = params.get("operation")
                && matches!(
                    op.trim().to_ascii_lowercase().as_str(),
                    "text_to_3d" | "image_to_3d" | "generate"
                )
            {
                params.remove("operation");
            }
        }
        (false, "3d") => {
            let mut refs = Vec::new();
            for key in [
                "image",
                "images",
                "views",
                "image_path",
                "image_paths",
                "image_url",
                "image_urls",
            ] {
                refs.extend(take_string_or_array(&mut params, key)?);
            }
            if !refs.is_empty() {
                params.insert(
                    "images".into(),
                    Value::Array(refs.into_iter().map(Value::String).collect()),
                );
            }
            move_key_if_missing(&mut params, "output_format", "format");
            move_key_if_missing(&mut params, "texture_quality", "tier");
        }
        (true, "enhance") => {
            let mut extra_imgs = Vec::new();
            for key in ["images", "image_path", "image_url"] {
                extra_imgs.extend(take_string_or_array(&mut params, key)?);
            }
            if let Some(first) = extra_imgs.into_iter().next()
                && !params.contains_key("image")
            {
                params.insert("image".into(), Value::String(first));
            }
            move_key_if_missing(&mut params, "resolution", "target_resolution");
            move_key_if_missing(&mut params, "size", "target_resolution");
            move_key_if_missing(&mut params, "format", "output_format");
        }
        _ => {}
    }

    Ok(NormalizedParams {
        params,
        wait,
        output_dir_override,
    })
}

struct PreparedRequest {
    body: Vec<u8>,
    wait: bool,
    output_dir_override: Option<PathBuf>,
}

fn prepare_body(
    item: &MediaModelItem,
    raw_params: Map<String, Value>,
) -> Result<PreparedRequest, String> {
    let NormalizedParams {
        mut params,
        wait,
        output_dir_override,
    } = normalize_params(item, raw_params)?;

    if item.kind == "3d"
        && let Some(spec) = item.x_spec.as_ref()
    {
        let count = ["image", "views"]
            .iter()
            .filter_map(|&key| params.get(key))
            .map(|v| v.as_array().map_or(1, Vec::len))
            .sum::<usize>();
        let max = spec["max_reference_images"].as_u64().unwrap_or(6).min(6) as usize;
        let min = usize::from(spec["model3d"]["requires_multi_view"] == true);
        if !(min..=max).contains(&count) {
            return Err(format!("请提供 {min} 至 {max} 张参考图片。"));
        }
    }

    let inline_data_url = item.requires_quote();
    let mut remaining = MAX_REQUEST * 3 / 4;
    for (key, value) in &mut params {
        if !fields(item).split_ascii_whitespace().any(|f| f == key) {
            return Err(format!(
                "params 含不支持的字段 '{key}'，请先查 spec（支持字段：{}）。",
                fields(item)
            ));
        }
        match key.as_str() {
            "image"
            | "views"
            | "images"
            | "mask_path"
            | "end_image"
            | "video"
            | "reference_images"
            | "source_url" => prepare_ref(value, &mut remaining, inline_data_url)?,
            "media" => {
                for input in value.as_array_mut().ok_or("media 需要数组。")? {
                    prepare_ref(
                        input.get_mut("url").ok_or("media 缺少 url。")?,
                        &mut remaining,
                        inline_data_url,
                    )?;
                }
            }
            _ => {}
        }
    }
    params.insert("model".to_owned(), json!(item.model));
    let body = serde_json::to_vec(&params).map_err(|_| "参数格式无效。")?;
    if body.len() > MAX_REQUEST {
        return Err("请求超过 32 MiB，请减少素材。".into());
    }
    Ok(PreparedRequest {
        body,
        wait,
        output_dir_override,
    })
}

fn classic_price(item: &MediaModelItem, body: &[u8]) -> Result<u64, String> {
    let args: Value = serde_json::from_slice(body).map_err(|_| "请求格式无效。")?;
    let resolution = opt_string(&args, "resolution");
    let price = match item.kind.as_str() {
        "image" => {
            let count = opt_u64(&args, "n")?.unwrap_or(1);
            if !(1..=4).contains(&count) {
                return Err("n 必须介于 1 与 4 之间。".into());
            }
            estimate_image_cny(
                item,
                resolution.or_else(|| opt_string(&args, "size")).as_deref(),
                count,
            )
        }
        "video" => {
            let res = choose_video_resolution(item, resolution.as_deref());
            let is_per_request = matches!(
                item.unit.trim().to_ascii_lowercase().as_str(),
                "per_request" | "per_video" | "per_task"
            );
            let duration = if opt_u64(&args, "duration")?.is_some() || !is_per_request {
                choose_video_duration(item, opt_u64(&args, "duration")?)?
            } else {
                1
            };
            estimate_video_cny(item, &res, duration)
        }
        "audio" => {
            let text = opt_string(&args, "text")
                .or_else(|| opt_string(&args, "prompt"))
                .ok_or_else(|| "Missing or empty required string argument 'text'.".to_string())?;
            estimate_audio_cny_with_duration(item, text.chars().count(), None, None)
        }
        "3d" => estimate_3d_cny(item, opt_string(&args, "tier").as_deref()),
        _ => None,
    }
    .ok_or("该模型暂无可用价格。")?;
    price_e4(&format!("{price:.4}"))
}

fn infer_kind_from_params(params: &Map<String, Value>) -> &'static str {
    if let Some(op) = params.get("operation").and_then(Value::as_str) {
        let lower = op.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "edit" | "edits" | "i2i" | "img2img" | "t2i" | "txt2img" | "image_edit" | "cutout"
        ) {
            return "image";
        }
        if matches!(lower.as_str(), "t2v" | "i2v" | "v2v" | "flf" | "extend") {
            return "video";
        }
        if matches!(lower.as_str(), "tts" | "speech" | "music" | "audio") {
            return "audio";
        }
        if let Some(k) = crate::catalog::inferred_kind_for_operation(&lower) {
            return k;
        }
    }
    if params.contains_key("video")
        || params.contains_key("video_path")
        || params.contains_key("video_url")
        || params.contains_key("end_image")
        || params.contains_key("end_image_path")
        || params.contains_key("duration")
        || params.contains_key("seconds")
        || params.contains_key("generate_audio")
        || params.contains_key("media")
    {
        return "video";
    }
    if params.contains_key("voice")
        || params.contains_key("speed")
        || ((params.contains_key("text") || params.contains_key("input"))
            && !params.contains_key("prompt"))
    {
        return "audio";
    }
    if params.contains_key("views")
        || params.contains_key("mesh_quality")
        || params.contains_key("texture_quality")
        || params.contains_key("tier")
    {
        return "3d";
    }
    if params.contains_key("target_resolution") || params.contains_key("source_url") {
        return "enhance";
    }
    "image"
}

fn infer_operation_hint(kind: &str, params: &Map<String, Value>) -> Option<String> {
    if let Some(op) = params.get("operation").and_then(Value::as_str) {
        return Some(match kind {
            "image" => normalize_image_operation(op),
            "video" => normalize_video_operation(op),
            "audio" => normalize_audio_operation(op),
            _ => op.trim().to_ascii_lowercase(),
        });
    }
    match kind {
        "image" => {
            let has_img = ["image", "images", "image_path", "image_paths", "image_url", "image_urls", "mask", "mask_path"]
                .iter()
                .any(|k| params.get(*k).is_some_and(|v| !v.is_null()));
            Some(if has_img {
                "image_to_image".to_string()
            } else {
                "text_to_image".to_string()
            })
        }
        "video" => {
            if params.get("video").or_else(|| params.get("video_path")).or_else(|| params.get("video_url")).is_some() {
                Some("video_to_video".to_string())
            } else if params.get("end_image").or_else(|| params.get("end_image_path")).is_some() {
                Some("first_last_frame_to_video".to_string())
            } else if params.get("image").or_else(|| params.get("images")).or_else(|| params.get("image_path")).is_some() {
                Some("image_to_video".to_string())
            } else {
                Some("text_to_video".to_string())
            }
        }
        _ => None,
    }
}

fn merge_catalogs(public: &MediaCatalog, account: &MediaCatalog) -> MediaCatalog {
    let mut combined = account.clone();
    if combined.confirm_threshold_cny.is_none() {
        combined.confirm_threshold_cny = public.confirm_threshold_cny;
    }
    let mut rows: Vec<_> = public
        .items
        .iter()
        .filter(|m| visible(public, m))
        .cloned()
        .collect();
    rows.extend(account.items.iter().cloned());
    rows.sort_by_key(|m| m.display_order.filter(|n| *n > 0).unwrap_or(u32::MAX));
    combined.items = rows;
    combined
}

fn resolve_run_target(
    g: &Gateway,
    model: Option<String>,
    kind: Option<String>,
    params: &Map<String, Value>,
) -> Result<(MediaCatalog, MediaModelItem), String> {
    if let Some(k) = kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        route(k)?;
    }
    if let Some(req_model) = model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let catalog = g.catalog_for(req_model)?;
        let item = listed(&catalog, req_model)?.clone();
        if let Some(k) = kind.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !item.kind.eq_ignore_ascii_case(k)
        {
            return Err(format!(
                "模型 '{}' 属于 {} 类别，与指定的 kind='{}' 不一致。",
                item.model, item.kind, k
            ));
        }
        return Ok((catalog, item));
    }

    let target_kind = kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| infer_kind_from_params(params));
    route(target_kind)?;

    let public = g.classics().ok();
    let account = g.authorized().ok();
    let merged = match (&public, &account) {
        (Some(pub_cat), Some(acc_cat)) => merge_catalogs(pub_cat, acc_cat),
        (Some(pub_cat), None) => pub_cat.clone(),
        (None, Some(acc_cat)) => acc_cat.clone(),
        (None, None) => return Err(NOT_LISTED.into()),
    };

    let candidates: Vec<&MediaModelItem> = merged
        .items
        .iter()
        .filter(|m| m.kind == target_kind && visible(&merged, m))
        .collect();
    if candidates.is_empty() {
        return Err(format!(
            "当前账号暂无可用的 {target_kind} 模型，请调用 media(action=\"list\") 查看可用模型。"
        ));
    }

    let op_hint = infer_operation_hint(target_kind, params);
    let pool: Vec<&MediaModelItem> = if let Some(op) = op_hint.as_deref() {
        let explicit: Vec<&MediaModelItem> = candidates
            .iter()
            .copied()
            .filter(|m| m.supports_operation(op))
            .collect();
        if !explicit.is_empty() {
            explicit
        } else {
            let compat: Vec<&MediaModelItem> = candidates
                .iter()
                .copied()
                .filter(|m| m.operations.is_empty())
                .collect();
            if !compat.is_empty() {
                compat
            } else {
                candidates
            }
        }
    } else {
        candidates
    };

    let chosen = pool
        .iter()
        .copied()
        .find(|m| m.is_default)
        .unwrap_or(pool[0])
        .clone();

    let effective_catalog = if chosen.requires_quote() {
        let mut acc = account.ok_or_else(|| NOT_LISTED.to_string())?;
        if acc.confirm_threshold_cny.is_none() {
            acc.confirm_threshold_cny = merged.confirm_threshold_cny;
        }
        acc
    } else {
        let mut pub_cat = public.ok_or_else(|| NOT_LISTED.to_string())?;
        if pub_cat.confirm_threshold_cny.is_none() {
            pub_cat.confirm_threshold_cny = merged.confirm_threshold_cny;
        }
        pub_cat
    };
    Ok((effective_catalog, chosen))
}

fn extended_poll_interval(kind: &str) -> Duration {
    if let Ok(raw) = std::env::var("TM_MEDIA_POLL_INTERVAL_MS")
        && let Ok(ms) = raw.trim().parse::<u64>()
    {
        return Duration::from_millis(ms.max(10));
    }
    let ms = if matches!(kind, "image" | "audio" | "enhance") {
        DEFAULT_EXTENDED_FAST_POLL_MS
    } else {
        DEFAULT_EXTENDED_SLOW_POLL_MS
    };
    Duration::from_millis(ms)
}

fn request_extended_quote(
    g: &Gateway,
    model: &str,
    body: &[u8],
) -> Result<(String, String, u64, String, Duration), String> {
    let raw = g
        .post(QUOTE_PATH, body, None)
        .map_err(|_| "网关未响应，报价失败，请稍后重试。".to_string())?;
    let status = raw.status().as_u16();
    if !raw.status().is_success() {
        let bytes = read_response_body_limited(raw, 64 * 1024).unwrap_or_default();
        if is_definite_rejection_status(status) {
            let detail = extract_json_error_detail(&bytes);
            return Err(format_definite_http_error(
                status,
                detail.as_deref(),
                g.creds.api_key.as_deref(),
            ));
        }
        return Err(format!("报价服务暂不可用（HTTP {status}），请稍后重试。"));
    }
    let reply = read_json(raw)?;
    let id = req_non_empty_string(&reply, "quote_id")?;
    if !valid_id(&id, "mq_", 32) || reply["model"] != model {
        return Err("报价与请求不符。".into());
    }
    let expiry = req_non_empty_string(&reply, "expires_at")?;
    let ttl = OffsetDateTime::parse(&expiry, &Rfc3339)
        .ok()
        .and_then(|t| Duration::try_from(t - OffsetDateTime::now_utc()).ok())
        .filter(|d| !d.is_zero())
        .ok_or("报价已过期或本机时间不正确。")?;
    let amount = req_non_empty_string(&reply, "amount_cny")?;
    let amount_e4 = price_e4(&amount)?;
    Ok((id, amount, amount_e4, expiry, ttl.min(QUOTE_TTL)))
}

fn attach_completed_files(
    g: &Gateway,
    summary: &mut Value,
    reply: &Value,
    kind: &str,
    output_dir: Option<&Path>,
) -> Result<(), String> {
    let id = summary["task_id"].as_str().unwrap().to_string();
    let count = reply["output_count"]
        .as_u64()
        .filter(|n| (1..=4).contains(n))
        .ok_or("成品数量无效。")?;
    let dir = output_dir.unwrap_or_else(|| Path::new("."));
    let mut files = Vec::new();
    for i in 0..count {
        let file = download(g, kind, &id, i, dir)
            .map_err(|e| format!("{e}仅重试原 task，勿重新下单。"))?;
        files.push(file);
    }
    if !files.is_empty() {
        let output_paths: Vec<Value> = files
            .iter()
            .filter_map(|f| f.get("absolute_path").cloned())
            .collect();
        let markdown = files
            .iter()
            .filter_map(|f| f["markdown"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(first_path) = files[0].get("absolute_path").cloned() {
            summary["output_path"] = first_path;
        }
        summary["output_paths"] = Value::Array(output_paths);
        if let Some(first_url) = files[0].get("file_url").cloned() {
            summary["file_url"] = first_url;
        }
        if !markdown.is_empty() {
            summary["markdown"] = Value::String(markdown);
        }
    }
    summary["files"] = Value::Array(files);
    summary.as_object_mut().unwrap().remove("next");
    Ok(())
}

fn poll_extended_until_done(
    g: &Gateway,
    kind: &str,
    model: &str,
    quote_id: &str,
    initial_reply: Value,
    output_dir: Option<&Path>,
    wait: bool,
) -> Result<Value, String> {
    let mut reply = initial_reply;
    let mut summary = task_summary(&reply, kind, None)?;
    summary["model"] = json!(model);
    let task_id = summary["task_id"].as_str().unwrap().to_string();
    let status = summary["status"].as_str().unwrap_or("unknown");

    if status == "failed" {
        let detail = extract_error_message(&reply)
            .map(|d| sanitize_upstream_detail(&d, g.creds.api_key.as_deref()))
            .filter(|s| !s.is_empty());
        return Err(match detail {
            Some(msg) => format!("任务执行失败（{task_id}）：{msg}。可调整提示词或参数后重试。"),
            None => format!("任务执行失败（{task_id}），请勿自动盲目重试。"),
        });
    }
    if status == "completed" {
        attach_completed_files(g, &mut summary, &reply, kind, output_dir)?;
        return Ok(summary);
    }
    if !wait || !matches!(status, "queued" | "in_progress") {
        return Ok(summary);
    }

    let poll_path = format!("{}/{task_id}", route(kind)?);
    let poll_interval = extended_poll_interval(kind);
    let max_wait = max_wait_from_env();
    let started = Instant::now();

    loop {
        if started.elapsed() >= max_wait {
            summary["quote_id"] = json!(quote_id);
            summary["next"] = json!(
                "任务仍在处理中，请稍后调用 media(action=\"task\", kind, task_id) 查询并下载，勿重新提交。"
            );
            return Ok(summary);
        }
        let remaining = max_wait.saturating_sub(started.elapsed());
        std::thread::sleep(poll_interval.min(remaining));

        let req = g.request(reqwest::Method::GET, &poll_path, "task")?;
        let raw = req.send().map_err(|_| {
            format_uncertain_error("轮询任务状态时网络中断或超时", Some(quote_id), Some(&task_id))
        })?;
        let code = raw.status().as_u16();
        if !raw.status().is_success() {
            return Err(format_uncertain_error(
                &format!("轮询任务状态异常（HTTP {code}）"),
                Some(quote_id),
                Some(&task_id),
            ));
        }
        reply = read_json(raw).map_err(|_| {
            format_uncertain_error("轮询任务返回格式异常", Some(quote_id), Some(&task_id))
        })?;
        summary = task_summary(&reply, kind, Some(&task_id))?;
        summary["model"] = json!(model);
        let st = summary["status"].as_str().unwrap_or("unknown");
        if st == "completed" {
            attach_completed_files(g, &mut summary, &reply, kind, output_dir)?;
            return Ok(summary);
        }
        if st == "failed" {
            let detail = extract_error_message(&reply)
                .map(|d| sanitize_upstream_detail(&d, g.creds.api_key.as_deref()))
                .filter(|s| !s.is_empty());
            return Err(match detail {
                Some(msg) => {
                    format!("任务执行失败（{task_id}）：{msg}。可调整提示词或参数后重试。")
                }
                None => format!("任务执行失败（{task_id}），请勿自动盲目重试。"),
            });
        }
        if !matches!(st, "queued" | "in_progress") {
            return Ok(summary);
        }
    }
}

impl MediaRuntime {
    pub fn media(&self, args: &Value) -> Result<Value, String> {
        let action = serde_json::from_value(args.clone()).map_err(|_| {
            "请核对 action 及参数。支持 run/list/spec/task/quote/submit；submit 仅接受 quote_id、confirmed_cny 字符串和可选 output_dir。"
        })?;
        let creds = crate::credentials::media_credentials(self.host);
        let gateway = Gateway::new(&creds)?;
        let owner = gateway.owner().ok();
        self.compact
            .quotes
            .borrow_mut()
            .retain(|q| q.expires > Instant::now() && Some(q.owner) == owner);
        self.perform(&gateway, action)
            .map_err(|e| redact_optional_secret(&e, creds.api_key.as_deref()))
    }

    fn execute_classic(
        &self,
        g: &Gateway,
        catalog: MediaCatalog,
        kind: &str,
        model: &str,
        body: &[u8],
        wait: bool,
        output_dir: Option<&Path>,
    ) -> Result<Value, String> {
        let mut args: Value = serde_json::from_slice(body).map_err(|_| "无效请求参数。")?;
        args["wait"] = json!(wait);
        if let Some(dir) = output_dir
            && opt_string(&args, "output_path").is_none()
        {
            args["output_dir"] = Value::String(dir.to_string_lossy().into_owned());
        }
        let key = g.creds.api_key_required()?;
        self.catalog_cache.set_live(g.creds, catalog);
        let result = match kind {
            "image" => self.run_image_request(
                g.creds,
                key,
                &args,
                "generate_image",
                None,
                "tm-image",
            ),
            "video" => self.generate_video_inner(g.creds, key, &args),
            "audio" => self.generate_audio_inner(g.creds, key, &args),
            "3d" => self.generate_3d_inner(g.creds, key, &args),
            _ => Err(MediaCallError::LocalRejected(NOT_LISTED.into())),
        };
        let output =
            result.map_err(|e| format_classic_call_error(e, g.creds.api_key.as_deref()))?;
        Ok(classic_task(output, kind, model))
    }

    fn submit_extended(
        &self,
        g: &Gateway,
        kind: &str,
        model: &str,
        quote_id: &str,
        body: &[u8],
        output_dir: Option<&Path>,
        wait: bool,
    ) -> Result<Value, String> {
        let raw = g
            .post(route(kind)?, body, Some(quote_id))
            .map_err(|reason| format_uncertain_error(&reason, Some(quote_id), None))?;
        let status = raw.status().as_u16();
        if status == 409 {
            // A stale quote is distinct from a pending or already-bound task.
            let bytes = read_response_body_limited(raw, 64 * 1024).unwrap_or_default();
            if serde_json::from_slice::<Value>(&bytes)
                .is_ok_and(|v| v["error"]["code"] == "invalid_quote")
            {
                self.compact.forget(quote_id);
                return Err("报价已变化或失效，禁止重投。请先用 task(quote_id) 核实原单。确认未受理后，重新报价并取得用户再次确认。".into());
            }
            return Err(format_uncertain_error("提交状态冲突（HTTP 409）", Some(quote_id), None));
        }
        if !raw.status().is_success() {
            let bytes = read_response_body_limited(raw, 64 * 1024).unwrap_or_default();
            if is_definite_rejection_status(status) {
                let detail = extract_json_error_detail(&bytes);
                return Err(format_definite_http_error(
                    status,
                    detail.as_deref(),
                    g.creds.api_key.as_deref(),
                ));
            }
            return Err(format_uncertain_error(
                &format!("上游服务异常（HTTP {status}）"),
                Some(quote_id),
                None,
            ));
        }
        let reply = read_json(raw)
            .map_err(|_| format_uncertain_error("网关返回的数据无效", Some(quote_id), None))?;
        poll_extended_until_done(g, kind, model, quote_id, reply, output_dir, wait)
    }

    fn perform(&self, g: &Gateway, action: Action) -> Result<Value, String> {
        match action {
            Action::Run {
                model,
                kind,
                params,
                output_dir,
            } => {
                let (catalog, item) = resolve_run_target(g, model, kind, &params)?;
                let prepared = prepare_body(&item, params)?;
                let effective_output_dir = output_dir.or(prepared.output_dir_override);
                let threshold_e4 = confirm_threshold_e4(&catalog);

                if item.requires_quote() {
                    let owner = g.owner()?;
                    let (id, amount, amount_e4, expires, ttl) =
                        request_extended_quote(g, &item.model, &prepared.body)?;
                    // 核心产品规则：图片永远免确认；非图片仅 > 阈值（默认 ¥10）才返回报价待确认。
                    if item.kind != "image" && amount_e4 > threshold_e4 {
                        self.compact.remember(Quote {
                            id: id.clone(),
                            owner,
                            model: item.model.clone(),
                            kind: item.kind.clone(),
                            amount_e4,
                            body: prepared.body,
                            wait: prepared.wait,
                            output_dir: effective_output_dir,
                            expires: Instant::now() + ttl,
                        });
                        return Ok(json!({
                            "needs_confirmation": true,
                            "model": item.model,
                            "kind": item.kind,
                            "quote_id": id,
                            "amount_cny": amount,
                            "confirm_threshold_cny": format_cny_e4(threshold_e4),
                            "unit": item.unit,
                            "expires_at": expires,
                            "next": "本次非图片任务费用超过确认阈值，请向用户展示模型与费用，取得明确同意后调用 media(action=\"submit\", quote_id, confirmed_cny)。"
                        }));
                    }
                    return self.submit_extended(
                        g,
                        &item.kind,
                        &item.model,
                        &id,
                        &prepared.body,
                        effective_output_dir.as_deref(),
                        prepared.wait,
                    );
                }

                // 经典模型：图片永远免确认；非图片估算金额 > 阈值才返回报价待确认。
                if item.kind != "image" {
                    match classic_price(&item, &prepared.body) {
                        Ok(amount_e4) if amount_e4 > threshold_e4 => {
                            let owner = g.owner()?;
                            let id = format!(
                                "local_{}_{}",
                                now_epoch_millis(),
                                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
                            );
                            let amount = format_cny_e4(amount_e4);
                            self.compact.remember(Quote {
                                id: id.clone(),
                                owner,
                                model: item.model.clone(),
                                kind: item.kind.clone(),
                                amount_e4,
                                body: prepared.body,
                                wait: prepared.wait,
                                output_dir: effective_output_dir,
                                expires: Instant::now() + QUOTE_TTL,
                            });
                            return Ok(json!({
                                "needs_confirmation": true,
                                "model": item.model,
                                "kind": item.kind,
                                "quote_id": id,
                                "amount_cny": amount,
                                "confirm_threshold_cny": format_cny_e4(threshold_e4),
                                "unit": item.unit,
                                "warning": "按当前目录估算，5 分钟内有效。经典接口不锁价，不保证幂等。",
                                "next": "本次非图片任务预估费用超过确认阈值，请向用户展示模型与费用，取得明确同意后调用 media(action=\"submit\", quote_id, confirmed_cny)。"
                            }));
                        }
                        Ok(_) => {}
                        Err(e) if e == "该模型暂无可用价格。" => {}
                        Err(e) => return Err(e),
                    }
                }

                self.execute_classic(
                    g,
                    catalog,
                    &item.kind,
                    &item.model,
                    &prepared.body,
                    prepared.wait,
                    effective_output_dir.as_deref(),
                )
            }
            Action::List { kind, page } => list(g, &self.compact, kind, page.unwrap_or(1)),
            Action::Spec { model } => Ok(spec(listed(&g.catalog_for(&model)?, &model)?)),
            Action::Quote { model, params } => {
                let owner = g.owner()?;
                let catalog = g.catalog_for(&model)?;
                let item = listed(&catalog, &model)?;
                let prepared = prepare_body(item, params)?;
                let kind = item.kind.clone();
                let (id, amount, amount_e4, expires, ttl) = if item.requires_quote() {
                    let (id, amount, amount_e4, expiry, ttl) =
                        request_extended_quote(g, &item.model, &prepared.body)?;
                    (id, amount, amount_e4, Some(expiry), ttl)
                } else {
                    let price = classic_price(item, &prepared.body)?;
                    let id = format!(
                        "local_{}_{}",
                        now_epoch_millis(),
                        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
                    );
                    (id, format_cny_e4(price), price, None, QUOTE_TTL)
                };
                self.compact.remember(Quote {
                    id: id.clone(),
                    owner,
                    model: item.model.clone(),
                    kind: kind.clone(),
                    amount_e4,
                    body: prepared.body,
                    wait: prepared.wait,
                    output_dir: prepared.output_dir_override,
                    expires: Instant::now() + ttl,
                });
                let mut result = json!({"model":item.model,"kind":kind,"quote_id":id,"amount_cny":amount,
                    "expires_at":expires,"next":"向用户展示模型和费用。仅在明确同意后 submit，confirmed_cny 填用户批准的人民币上限。"});
                if !item.requires_quote() {
                    result["warning"] = json!(
                        "按当前目录估算，5 分钟内有效。经典接口不锁价，不保证幂等，提交失败勿自动重试。"
                    );
                }
                Ok(result)
            }
            Action::Submit {
                quote_id,
                confirmed_cny,
                output_dir,
            } => {
                let approved = price_e4(&confirmed_cny)?;
                let (model, kind, amount_e4, body, wait, saved_output_dir, is_local, expires, owner) = {
                    let cache = self.compact.quotes.borrow();
                    let q = cache.iter().find(|q| q.id == quote_id).ok_or(
                        "本会话没有该有效报价。若已提交，仅用 task(quote_id) 查单，勿重新下单。",
                    )?;
                    (
                        q.model.clone(),
                        q.kind.clone(),
                        q.amount_e4,
                        q.body.clone(),
                        q.wait,
                        q.output_dir.clone(),
                        q.id.starts_with("local_"),
                        q.expires,
                        q.owner,
                    )
                };
                let catalog = g.catalog_for(&model)?;
                let item = listed(&catalog, &model)?.clone();
                if approved < amount_e4 {
                    return Err("报价超过用户授权金额，未提交。".into());
                }
                if kind != item.kind || expires <= Instant::now() || owner != g.owner()? {
                    return Err("报价已失效，未提交。".into());
                }
                let effective_output_dir = output_dir.or(saved_output_dir);
                if is_local && !item.requires_quote() {
                    if classic_price(&item, &body)? != amount_e4 {
                        return Err("目录价格已变化，未提交。".into());
                    }
                    // 无服务端幂等的旧接口每份本地估价只允许一次尝试。
                    self.compact.forget(&quote_id);
                    return self.execute_classic(
                        g,
                        catalog,
                        &kind,
                        &item.model,
                        &body,
                        wait,
                        effective_output_dir.as_deref(),
                    );
                }
                if !valid_id(&quote_id, "mq_", 32) || !item.requires_quote() {
                    return Err(NOT_LISTED.into());
                }
                self.submit_extended(
                    g,
                    &kind,
                    &item.model,
                    &quote_id,
                    &body,
                    effective_output_dir.as_deref(),
                    wait,
                )
            }
            Action::Task {
                kind,
                model,
                task_id,
                quote_id,
                output_dir,
            } => {
                if let (Some(kind), Some(model), Some(id), None) =
                    (&kind, &model, &task_id, &quote_id)
                    && let Some(legacy) = id.strip_prefix("classic:")
                {
                    let catalog = g.classics()?;
                    let item = listed(&catalog, model)?.clone();
                    if item.requires_quote()
                        || &item.kind != kind
                        || legacy.starts_with("mt_")
                        || legacy.is_empty()
                        || legacy.len() > 256
                        || !legacy
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                    {
                        return Err("经典任务编号或模型无效。".into());
                    }
                    self.catalog_cache.set_live(g.creds, catalog);
                    let mut task_args = json!({"model": item.model, "request_id": legacy});
                    if let Some(dir) = output_dir.as_deref() {
                        task_args["output_dir"] = Value::String(dir.to_string_lossy().into_owned());
                    }
                    let output = self
                        .get_media_task_inner(
                            g.creds,
                            g.creds.api_key_required()?,
                            &task_args,
                            "get_media_task",
                            Some(kind),
                        )
                        .map_err(|_| "经典任务查询失败，请稍后查原单。")?;
                    return Ok(classic_task(output, kind, &item.model));
                }
                // A previous task ID or quote is not evidence of current access.
                // The gateway separately checks ownership on polling and every file.
                let current = g.authorized().map_err(|_| NOT_LISTED)?;
                if !current.items.iter().any(|m| {
                    kind.as_ref().is_none_or(|k| k == &m.kind)
                        && model.as_ref().is_none_or(|id| id == &m.model)
                }) {
                    return Err(NOT_LISTED.into());
                }
                let reply = match (&kind, &task_id, &quote_id) {
                    (None, None, Some(id)) if valid_id(id, "mq_", 32) => {
                        response_json(g.request(
                            reqwest::Method::GET,
                            &format!("/api/v1/media/quotes/{id}"),
                            "task",
                        )?)?
                    }
                    (Some(kind), Some(id), None) if valid_id(id, "mt_", 64) => {
                        response_json(g.request(
                            reqwest::Method::GET,
                            &format!("{}/{id}", route(kind)?),
                            "task",
                        )?)?
                    }
                    _ => return Err("task 需要 kind 与 task_id，或仅提供 quote_id。".into()),
                };
                let kind = kind
                    .as_deref()
                    .or_else(|| reply["kind"].as_str())
                    .ok_or("任务缺少 kind。")?;
                let mut summary = task_summary(&reply, kind, task_id.as_deref())?;
                if reply["status"] == "completed" {
                    attach_completed_files(g, &mut summary, &reply, kind, output_dir.as_deref())?;
                }
                Ok(summary)
            }
        }
    }
}

fn classic_task(output: Value, kind: &str, model: &str) -> Value {
    if output["status"] == "pending"
        && let Some(id) = output["request_id"].as_str()
    {
        return json!({"kind":kind,"model":model,"task_id":format!("classic:{id}"),"status":"pending",
            "next":"用 task(kind,model,task_id) 查询和下载。"});
    }
    output
}

fn task_summary(reply: &Value, kind: &str, expected: Option<&str>) -> Result<Value, String> {
    route(kind)?;
    let id = req_non_empty_string(reply, "id")?;
    if !valid_id(&id, "mt_", 64)
        || expected.is_some_and(|v| v != id)
        || reply.get("kind").is_some_and(|k| k != kind)
    {
        return Err("任务标识不符，仅用 task(quote_id) 查单。".into());
    }
    let status = reply["status"]
        .as_str()
        .filter(|s| matches!(*s, "queued" | "in_progress" | "completed" | "failed"))
        .unwrap_or("unknown");
    let next = match status {
        "queued" | "in_progress" => "稍后用 task(kind,task_id) 查询。",
        "completed" => "用 task(kind,task_id) 下载。",
        "failed" => "任务失败，不自动重试。",
        _ => "受理状态未知，只用原编号查单，勿重新下单。",
    };
    let mut result = json!({"task_id":id,"kind":kind,"status":status,"next":next});
    if let Some(state) = reply["reservation_status"]
        .as_str()
        .filter(|s| matches!(*s, "held" | "settled" | "released"))
    {
        result["reservation_status"] = json!(state);
        if state == "held" {
            result["message"] = json!("余额暂时占用，实际扣费以终态为准。");
        }
    }
    for key in ["amount_cny", "reserved_cny"] {
        if let Some(amount) = reply[key]
            .as_str()
            .filter(|s| *s == "0.0000" || price_e4(s).is_ok())
        {
            result[key] = json!(amount);
        }
    }
    Ok(result)
}

fn download(g: &Gateway, kind: &str, id: &str, index: u64, dir: &Path) -> Result<Value, String> {
    let path = format!("{}/{id}/content?index={index}", route(kind)?);
    let mut resp = response(g.request(reqwest::Method::GET, &path, "download")?.timeout(
        Duration::from_secs(if matches!(kind, "video" | "3d" | "audio") {
            235
        } else {
            55
        }),
    ))?;
    let ct = resp
        .headers()
        .get("Content-Type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let invalid = "成品类型或大小无效。";
    if !matches!(
        ct.as_str(),
        "image/jpeg"
            | "image/png"
            | "image/webp"
            | "video/mp4"
            | "audio/mpeg"
            | "audio/mp3"
            | "model/gltf-binary"
            | "application/octet-stream"
    ) || resp
        .content_length()
        .is_some_and(|len| len == 0 || len > MAX_RESULT)
    {
        return Err(invalid.into());
    }
    let dir = fs::canonicalize(dir).map_err(|_| "output_dir 必须为已存在的可写目录。")?;
    let io_err = "成品下载或写入失败。";
    let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(|_| io_err)?;
    let count =
        std::io::copy(&mut resp.by_ref().take(MAX_RESULT + 1), &mut temp).map_err(|_| io_err)?;
    if count == 0 || count > MAX_RESULT {
        return Err(invalid.into());
    }
    temp.rewind().map_err(|_| io_err)?;
    let mut header = [0; 32];
    let n = temp.read(&mut header).map_err(|_| io_err)?;
    let (ext, mime) = detect_media_format(&header[..n], None, None, None, None);
    let actual = match ext {
        "png" | "jpg" | "webp" => "image",
        "mp4" => "video",
        "mp3" => "audio",
        "glb" => "3d",
        _ => return Err(invalid.into()),
    };
    if kind != actual && !(kind == "enhance" && matches!(actual, "image" | "video")) {
        return Err(invalid.into());
    }
    let dest = dir.join(format!(
        "tm-{kind}-{}-{}-{}.{}",
        &id[3..15],
        now_epoch_millis(),
        index + 1,
        ext
    ));
    temp.persist_noclobber(&dest).map_err(|_| io_err)?;
    let mut out = json!({"mime_type":mime});
    attach_display_metadata(&mut out, actual, &dest);
    out.as_object_mut().unwrap().remove("display_hint");
    Ok(out)
}
