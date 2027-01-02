//! 单工具按需发现。只用本机配置的网关，不接受目录或模型传入的请求地址。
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
const QUOTE_PATH: &str = "/api/v1/media/quote";
const NOT_LISTED: &str = "模型未上架或目录不可用，请重新 list。";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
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
        "operations":raw["operations"], "endpoints":raw["endpoints"]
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
        (false, "image") => "prompt images size n resolution aspect_ratio operation",
        (false, "video") => {
            "prompt image end_image video duration resolution aspect_ratio operation"
        }
        (false, "audio") => "text voice speed operation",
        (false, "3d") => "prompt images tier format",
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
        value["references"] = json!("仅限用户授权的 HTTPS 或 file:本地路径。");
    }
    if item.requires_quote() {
        value["input"] = json!(match item.kind.as_str() {
            "image" => "prompt 必填。image 接受单图或数组，n 为张数。",
            "video" =>
                "prompt 或参考素材。resolution 选档，seconds 须符合 durations，media 为 [{type,url}]。",
            "audio" if item.unit == "per_100_chars" =>
                "input 为配音文本，voice 可选。每 100 个 Unicode 字符计一份，不足一份按一份。",
            "audio" => "input 为配音文本，voice 可选。按次计费。",
            "3d" if value["x_spec"]["model3d"]["requires_multi_view"] == true =>
                "须提供参考图，views 按前后左右上下顺序传数组。分档键为 mesh_quality 和 texture_quality 以下划线连接。",
            "3d" if value["x_spec"]["model3d"]["text_mode_base_texture_only"] == true =>
                "分档键为 texture_quality。纯文生只支持 none，其他档位需参考图。",
            "3d" => "prompt 或参考图。若有分档，按 texture_quality 选择。",
            _ => "image 或 source_url 传入一张图，有分档时用 target_resolution。",
        });
    }
    if !item.requires_quote() {
        value["billing"] = json!("经典接口仅按目录估算，不锁价，不保证幂等。");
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
        let mut out = MediaCatalog {
            allow_images: true,
            allow_videos: true,
            allow_audio: true,
            allow_3d: true,
            allow_enhance: true,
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
        let Ok(mut account) = self.authorized() else {
            return classics;
        };
        if let Ok(public) = classics {
            let mut rows: Vec<_> = public
                .items
                .iter()
                .filter(|m| visible(&public, m))
                .cloned()
                .collect();
            rows.append(&mut account.items);
            rows.sort_by_key(|m| m.display_order.filter(|n| *n > 0).unwrap_or(u32::MAX));
            account.items = rows;
        }
        Ok(account)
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
        req.send().map_err(|_| "网关未响应。".into())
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

fn response_json(req: RequestBuilder) -> Result<Value, String> {
    read_json(response(req)?)
}

fn read_json(resp: Response) -> Result<Value, String> {
    serde_json::from_reader(resp.take(64 * 1024)).map_err(|_| "网关返回的数据无效。".into())
}

// 仅明确标注 file: 的媒体字段允许读取文件，拒绝符号链接、特殊文件和伪装成媒体的文本。
fn prepare_ref(field: &mut Value, remaining: &mut usize) -> Result<(), String> {
    if let Some(items) = field.as_array_mut() {
        for item in items {
            prepare_ref(item, remaining)?;
        }
        return Ok(());
    }
    let raw = field
        .as_str()
        .ok_or("素材须为 HTTPS 链接或 file:本地路径。")?;
    if raw.starts_with("https://") {
        return Ok(());
    }
    let path = Path::new(
        raw.strip_prefix("file:")
            .ok_or("本地素材路径请添加 file: 前缀。")?,
    );
    let err = "只支持有效且经授权的本地媒体文件，内联请求总大小上限 32 MiB。";
    let raw_path = path.to_string_lossy();
    if raw_path.starts_with("//") || raw_path.starts_with(r"\\") {
        return Err(err.into());
    }
    let meta = fs::symlink_metadata(path).map_err(|_| err)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > *remaining as u64 {
        return Err(err.into());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| err)?
        .take(*remaining as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| err)?;
    let (ext, mime) = detect_media_format(&bytes, None, None, None, None);
    if bytes.len() > *remaining
        || !matches!(
            ext,
            "png" | "jpg" | "webp" | "mp4" | "mp3" | "wav" | "m4a" | "ogg"
        )
    {
        return Err(err.into());
    }
    *remaining -= bytes.len();
    *field = Value::String(file_to_data_url(&bytes, mime));
    Ok(())
}

fn prepare_body(item: &MediaModelItem, mut params: Map<String, Value>) -> Result<Vec<u8>, String> {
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
    let mut remaining = MAX_REQUEST * 3 / 4;
    for (key, value) in &mut params {
        if !fields(item).split_ascii_whitespace().any(|f| f == key) {
            return Err("params 含不支持的字段，请先查 spec。".into());
        }
        match key.as_str() {
            "image" | "views" | "images" | "end_image" | "video" | "source_url" => {
                prepare_ref(value, &mut remaining)?
            }
            "media" => {
                for input in value.as_array_mut().ok_or("media 需要数组。")? {
                    prepare_ref(
                        input.get_mut("url").ok_or("media 缺少 url。")?,
                        &mut remaining,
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
    Ok(body)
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
            let duration = choose_video_duration(item, opt_u64(&args, "duration")?)?;
            estimate_video_cny(item, &res, duration)
        }
        "audio" => estimate_audio_cny_with_duration(
            item,
            req_non_empty_string(&args, "text")?.chars().count(),
            None,
            None,
        ),
        "3d" => estimate_3d_cny(item, opt_string(&args, "tier").as_deref()),
        _ => None,
    }
    .ok_or("该模型暂无可用价格。")?;
    price_e4(&format!("{price:.4}"))
}

impl MediaRuntime {
    pub fn media(&self, args: &Value) -> Result<Value, String> {
        let action = serde_json::from_value(args.clone()).map_err(|_|"请核对 action 及参数。submit 仅接受 quote_id 和已获用户明确同意的 confirmed_cny 字符串。")?;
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

    fn perform(&self, g: &Gateway, action: Action) -> Result<Value, String> {
        match action {
            Action::List { kind, page } => list(g, &self.compact, kind, page.unwrap_or(1)),
            Action::Spec { model } => Ok(spec(listed(&g.catalog_for(&model)?, &model)?)),
            Action::Quote { model, params } => {
                let owner = g.owner()?;
                let catalog = g.catalog_for(&model)?;
                let item = listed(&catalog, &model)?;
                let body = prepare_body(item, params)?;
                let kind = item.kind.clone();
                let (id, amount, expires, ttl) = if item.requires_quote() {
                    let reply = read_json(check_response(g.post(QUOTE_PATH, &body, None)?)?)?;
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
                    (
                        id,
                        req_non_empty_string(&reply, "amount_cny")?,
                        Some(expiry),
                        ttl.min(QUOTE_TTL),
                    )
                } else {
                    let price = classic_price(item, &body)?;
                    let id = format!(
                        "local_{}_{}",
                        now_epoch_millis(),
                        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
                    );
                    (
                        id,
                        format!("{}.{:04}", price / 10000, price % 10000),
                        None,
                        QUOTE_TTL,
                    )
                };
                self.compact.remember(Quote {
                    id: id.clone(),
                    owner,
                    model: model.clone(),
                    kind: kind.clone(),
                    amount_e4: price_e4(&amount)?,
                    body,
                    expires: Instant::now() + ttl,
                });
                let mut result = json!({"model":model,"kind":kind,"quote_id":id,"amount_cny":amount,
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
            } => {
                let approved = price_e4(&confirmed_cny)?;
                let mut cache = self.compact.quotes.borrow_mut();
                let index = cache.iter().position(|q| q.id == quote_id).ok_or(
                    "本会话没有该有效报价。若已提交，仅用 task(quote_id) 查单，勿重新下单。",
                )?;
                let q = &cache[index];
                let catalog = g.catalog_for(&q.model)?;
                let item = listed(&catalog, &q.model)?;
                if approved < q.amount_e4 {
                    return Err("报价超过用户授权金额，未提交。".into());
                }
                if q.kind != item.kind || q.expires <= Instant::now() || q.owner != g.owner()? {
                    return Err("报价已失效，未提交。".into());
                }
                if q.id.starts_with("local_") && !item.requires_quote() {
                    if classic_price(item, &q.body)? != q.amount_e4 {
                        return Err("目录价格已变化，未提交。".into());
                    }
                    // 无服务端幂等的旧接口每份本地估价只允许一次尝试。
                    let q = cache.remove(index).unwrap();
                    let mut args: Value =
                        serde_json::from_slice(&q.body).map_err(|_| "无效报价参数。")?;
                    args["wait"] = json!(false);
                    let key = g.creds.api_key_required()?;
                    self.catalog_cache.set_live(g.creds, catalog);
                    let output = match q.kind.as_str() {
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
                        _ => Err(NOT_LISTED.into()),
                    }
                    .map_err(|_| "经典接口调用失败，结果未确认，勿自动重试。")?;
                    return Ok(classic_task(output, &q.kind, &q.model));
                }
                if !valid_id(&q.id, "mq_", 32) || !item.requires_quote() {
                    return Err(NOT_LISTED.into());
                }
                let uncertain = |e: String| format!("{e}请用 task(quote_id) 核实，勿重新下单。");
                let raw = g
                    .post(route(&q.kind)?, &q.body, Some(&q.id))
                    .map_err(uncertain)?;
                if raw.status().as_u16() == 409 {
                    // A stale quote is distinct from a pending or already-bound task.
                    if read_json(raw).is_ok_and(|v| v["error"]["code"] == "invalid_quote") {
                        cache.remove(index);
                        return Err("报价已变化或失效，禁止重投。请先用 task(quote_id) 核实原单。确认未受理后，重新报价并取得用户再次确认。".into());
                    }
                    return Err(uncertain("提交状态冲突。".into()));
                }
                let response = check_response(raw).and_then(read_json).map_err(uncertain)?;
                task_summary(&response, &q.kind, None)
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
                    let item = listed(&catalog, model)?;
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
                    let output = self
                        .get_media_task_inner(
                            g.creds,
                            g.creds.api_key_required()?,
                            &json!({"model":model,"request_id":legacy}),
                            "get_media_task",
                            Some(kind),
                        )
                        .map_err(|_| "经典任务查询失败，请稍后查原单。")?;
                    return Ok(classic_task(output, kind, model));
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
                    let id = summary["task_id"].as_str().unwrap();
                    let count = reply["output_count"]
                        .as_u64()
                        .filter(|n| (1..=4).contains(n))
                        .ok_or("成品数量无效。")?;
                    let dir = output_dir.as_deref().unwrap_or_else(|| Path::new("."));
                    let mut files = Vec::new();
                    for i in 0..count {
                        let file = download(g, kind, id, i, dir)
                            .map_err(|e| format!("{e}仅重试原 task，勿重新下单。"))?;
                        files.push(file);
                    }
                    summary["files"] = Value::Array(files);
                    summary.as_object_mut().unwrap().remove("next");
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
