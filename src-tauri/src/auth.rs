//! Token Matrix C 端官网账号认证与官网跳转模块
//!
//! 职责：
//! 1. 通过 C 端官网 `POST /api/auth/login` 校验邮箱与密码（按需支持 6 位 TOTP 两步验证）；
//! 2. 携带登录态 Cookie 依次查询 `GET /api/console/home` 与 `POST /api/console/key/reveal` 获取用户专属 API Key；
//! 3. 获取 Key 后立即调用 `POST /api/auth/logout` 主动销毁临时网页会话，本地绝不保存用户密码或网页 Cookie；
//! 4. 提供受白名单约束的跨平台默认浏览器打开官网能力。

use crate::credential::{mask_email, validate_api_key};
use crate::diagnostics::Diagnostics;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const WEBSITE_ROOT: &str = "https://www.token-matrix.com";
pub const WALLET_RECHARGE_PATH: &str = "/console/wallet?from=installer";
pub const SUBSCRIPTION_PATH: &str = "/console/subscription";
pub const SUBSCRIPTION_INSTALLER_PATH: &str = "/console/subscription?from=installer";
/// 安装/验活所需的模型钱包最低可用余额：¥10（1000 分 / 100,000 E4）。
pub const INSTALL_MIN_BALANCE_FEN: i64 = 1_000;
pub const INSTALL_MIN_BALANCE_E4: i64 = 100_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

/// 将 E4（1/10000 元）向下截断格式化为人民币金额（如 `¥3.50`、`¥9.99`），避免 ¥9.9999 四舍五入显示为 ¥10.00。
pub fn format_yuan_from_e4(e4: i64) -> String {
    let fen = e4.max(0) / 100;
    format!("¥{}.{:02}", fen / 100, fen % 100)
}

/// 将最低门槛 E4 格式化为简洁金额（整元显示 `¥10`，否则保留两位小数）。
pub fn format_threshold_from_e4(min_e4: i64) -> String {
    let fen = min_e4.max(0) / 100;
    if fen % 100 == 0 {
        format!("¥{}", fen / 100)
    } else {
        format!("¥{}.{:02}", fen / 100, fen % 100)
    }
}

/// 生成冷静、自然、非说教的余额不足提示文案。
pub fn format_min_balance_notice(balance_e4: i64, min_e4: i64, for_login: bool) -> String {
    let threshold = format_threshold_from_e4(min_e4.max(INSTALL_MIN_BALANCE_E4));
    if balance_e4 <= 0 {
        if for_login {
            format!("当前模型钱包余额不足，充值满 {threshold} 后即可继续")
        } else {
            format!("当前模型钱包余额不足，前往官网充值满 {threshold} 后即可继续")
        }
    } else {
        let current = format_yuan_from_e4(balance_e4);
        format!("当前模型钱包余额 {current}，充值满 {threshold} 后即可继续")
    }
}

fn extract_model_wallet_balance_e4(doc: &Value) -> Option<i64> {
    if let Some(e4) = doc.pointer("/modelWallet/balanceE4").and_then(Value::as_i64) {
        return Some(e4);
    }
    doc.pointer("/modelWallet/balanceFen")
        .and_then(Value::as_i64)
        .map(|fen| fen.saturating_mul(100))
}

fn extract_installer_eligible(doc: &Value) -> Option<bool> {
    doc.get("installerEligible")
        .or_else(|| doc.get("installer_eligible"))
        .and_then(Value::as_bool)
}

fn extract_subscription_active(doc: &Value) -> Option<bool> {
    match doc.get("subscription") {
        Some(Value::Null) => Some(false),
        Some(Value::Object(obj)) => obj.get("active").and_then(Value::as_bool),
        _ => doc
            .get("hasActiveSubscription")
            .or_else(|| doc.get("has_active_subscription"))
            .and_then(Value::as_bool),
    }
}

fn extract_server_notice(doc: &Value, password_secret: &str) -> Option<String> {
    doc.get("notice")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Diagnostics::redact(s, Some(password_secret)))
}

fn extract_server_action_path(doc: &Value) -> Option<String> {
    let raw = doc
        .get("actionPath")
        .or_else(|| doc.get("action_path"))
        .and_then(Value::as_str);
    sanitize_installer_action_path(raw)
}

fn extract_min_install_e4(doc: &Value) -> Option<i64> {
    doc.get("minInstallE4")
        .or_else(|| doc.pointer("/modelWallet/minInstallE4"))
        .and_then(Value::as_i64)
        .or_else(|| {
            doc.get("minInstallFen")
                .or_else(|| doc.pointer("/modelWallet/minInstallFen"))
                .and_then(Value::as_i64)
                .map(|fen| fen.saturating_mul(100))
        })
}

/// 校验服务端下发的 `actionPath`：仅允许白名单内的 `/console/*` 安全相对路径，
/// 严禁开放任意外链、协议相对 URL（`//`）、路径穿越（`..`）或未登记查询参数。
pub fn sanitize_installer_action_path(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if !trimmed.starts_with('/') || trimmed.starts_with("//") || trimmed.contains("..") {
        return None;
    }
    match trimmed {
        "/console"
        | "/console/center"
        | "/console/wallet"
        | WALLET_RECHARGE_PATH
        | SUBSCRIPTION_PATH
        | SUBSCRIPTION_INSTALLER_PATH => Some(trimmed.to_owned()),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoginEligibilityDecision {
    Allow,
    Block {
        message: String,
        action_path: String,
        balance_e4: Option<i64>,
        min_e4: i64,
    },
}

fn evaluate_login_eligibility(
    home_doc: &Value,
    mw_doc: Option<&Value>,
    password_secret: &str,
) -> LoginEligibilityDecision {
    let effective_balance_e4 = mw_doc
        .and_then(extract_model_wallet_balance_e4)
        .or_else(|| extract_model_wallet_balance_e4(home_doc));
    let min_e4 = mw_doc
        .and_then(extract_min_install_e4)
        .or_else(|| extract_min_install_e4(home_doc))
        .unwrap_or(INSTALL_MIN_BALANCE_E4)
        .max(INSTALL_MIN_BALANCE_E4);

    let make_block = |primary_doc: Option<&Value>| {
        let notice = primary_doc
            .and_then(|d| extract_server_notice(d, password_secret))
            .or_else(|| extract_server_notice(home_doc, password_secret))
            .unwrap_or_else(|| {
                format_min_balance_notice(effective_balance_e4.unwrap_or(0), min_e4, true)
            });
        let action_path = primary_doc
            .and_then(extract_server_action_path)
            .or_else(|| extract_server_action_path(home_doc))
            .unwrap_or_else(|| WALLET_RECHARGE_PATH.to_owned());
        LoginEligibilityDecision::Block {
            message: notice,
            action_path,
            balance_e4: effective_balance_e4,
            min_e4,
        }
    };

    // 1. 优先采信实时刷新的 POST /api/console/model-wallet 门禁结论：
    //    显式 installerEligible=true/false 拥有最高权威；仅在缺失 installerEligible 时才参考 subscription.active 或余额回退。
    if let Some(mw) = mw_doc {
        match extract_installer_eligible(mw) {
            Some(true) => return LoginEligibilityDecision::Allow,
            Some(false) => return make_block(Some(mw)),
            None => match extract_subscription_active(mw) {
                Some(true) => return LoginEligibilityDecision::Allow,
                // model-wallet 明确返回 subscription=null/active=false 且未带 installerEligible 时，
                // 绝不回退到可能已过期的 home.subscription.active=true；直接走按量余额门槛复核。
                Some(false) => {
                    return match effective_balance_e4 {
                        Some(b) if b < min_e4 => make_block(Some(mw)),
                        _ => LoginEligibilityDecision::Allow,
                    };
                }
                None => {}
            },
        }
    }

    // 2. 其次采信 GET /api/console/home 的门禁字段（model-wallet 暂不可用或未携带新字段时）
    match extract_installer_eligible(home_doc) {
        Some(true) => return LoginEligibilityDecision::Allow,
        Some(false) => return make_block(None),
        None => {
            if extract_subscription_active(home_doc) == Some(true) {
                return LoginEligibilityDecision::Allow;
            }
        }
    }

    // 3. 兼容老服务端（缺少 installerEligible 且无有效订阅）：保留旧 ¥10 余额门槛回退判断
    if let Some(balance_e4) = effective_balance_e4 {
        if balance_e4 < min_e4 {
            return make_block(mw_doc);
        }
    }

    LoginEligibilityDecision::Allow
}
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailLoginRequest {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub totp_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LoginErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_path: Option<String>,
}

impl LoginErrorPayload {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            action_path: None,
        }
    }

    pub fn with_action(
        code: impl Into<String>,
        message: impl Into<String>,
        action_path: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            action_path: Some(action_path.into()),
        }
    }
}

impl fmt::Display for LoginErrorPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone)]
pub struct WebsiteAuthResult {
    pub email: String,
    pub nickname: Option<String>,
    pub api_key: Zeroizing<String>,
}

/// 解析生效的 C 端官网根地址：生产固定为 `https://www.token-matrix.com`；
/// 仅当 `TOKEN_MATRIX_SITE_URL` 指向本机回环地址时允许本地测试覆盖。
pub fn effective_website_root() -> String {
    if let Ok(raw) = std::env::var("TOKEN_MATRIX_SITE_URL") {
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
    WEBSITE_ROOT.to_owned()
}

/// 按白名单解析允许打开的官网目标页面 URL，禁止任意路径或外部域名跳转。
pub fn resolve_website_url(path: Option<&str>) -> Result<String, String> {
    resolve_website_url_with_root(&effective_website_root(), path)
}

pub fn resolve_website_url_with_root(site_root: &str, path: Option<&str>) -> Result<String, String> {
    let base = site_root.trim().trim_end_matches('/');
    let raw = path.unwrap_or("").trim();
    let suffix = match raw {
        "" | "/" | "home" => "",
        "/login" | "login" => "/login",
        "/register" | "register" => "/register",
        "/forgot" | "forgot" => "/forgot",
        "/console" | "console" => "/console",
        "/console/center" | "console/center" | "center" => "/console/center",
        "/console/wallet" | "console/wallet" | "wallet" => "/console/wallet",
        "/console/wallet?from=installer"
        | "console/wallet?from=installer"
        | "wallet?from=installer" => WALLET_RECHARGE_PATH,
        "/console/subscription" | "console/subscription" | "subscription" => SUBSCRIPTION_PATH,
        "/console/subscription?from=installer"
        | "console/subscription?from=installer"
        | "subscription?from=installer" => SUBSCRIPTION_INSTALLER_PATH,
        _ => return Err("不支持打开该页面地址".into()),
    };
    Ok(format!("{base}{suffix}"))
}

/// 使用系统默认浏览器打开白名单内的 C 端官网页面。
pub fn open_website(path: Option<&str>) -> Result<(), String> {
    let url = resolve_website_url(path)?;
    open_external_url(&url)
}

pub(crate) fn open_external_url(url: &str) -> Result<(), String> {

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("无法打开系统浏览器: {e}"))?;
        Ok(())
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn()
            .map_err(|e| format!("无法打开系统浏览器: {e}"))?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("无法打开系统浏览器: {e}"))?;
        Ok(())
    }
}

fn normalize_email(raw: &str) -> Result<String, LoginErrorPayload> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(LoginErrorPayload::new("INVALID_INPUT", "请输入邮箱"));
    }
    if trimmed.len() > 254 || trimmed.bytes().any(|b| !b.is_ascii_graphic()) {
        return Err(LoginErrorPayload::new("INVALID_INPUT", "邮箱格式不对"));
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(LoginErrorPayload::new("INVALID_INPUT", "邮箱格式不对"));
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return Err(LoginErrorPayload::new("INVALID_INPUT", "邮箱格式不对"));
    }
    Ok(trimmed)
}

fn extract_origin(site_root: &str) -> Result<String, LoginErrorPayload> {
    let parsed = reqwest::Url::parse(site_root)
        .map_err(|_| LoginErrorPayload::new("OTHER", "官网地址配置无效"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| LoginErrorPayload::new("OTHER", "官网地址配置无效"))?;
    let mut origin = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        let is_default = (parsed.scheme() == "https" && port == 443)
            || (parsed.scheme() == "http" && port == 80);
        if !is_default {
            origin.push_str(&format!(":{port}"));
        }
    }
    Ok(origin)
}

fn build_auth_client(site_root: &str, force_direct: bool) -> Result<Client, LoginErrorPayload> {
    let is_loopback = reqwest::Url::parse(site_root)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "127.0.0.1" | "localhost" | "::1" | "[::1]"))
        })
        .unwrap_or(false);

    let mut builder = Client::builder()
        .cookie_store(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("TokenMatrixSetup/{}", env!("CARGO_PKG_VERSION")));
    if is_loopback || force_direct {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| LoginErrorPayload::new("NETWORK", format!("初始化登录客户端失败: {e}")))
}

async fn read_bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>, LoginErrorPayload> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| LoginErrorPayload::new("NETWORK", "读取官网响应超时或中断，请稍后重试"))?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(LoginErrorPayload::new("OTHER", "官网响应体积超出限制"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn parse_error_reason_and_message(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(doc) = serde_json::from_slice::<Value>(body) else {
        return (None, None);
    };
    let reason = doc
        .pointer("/data/reason")
        .or_else(|| doc.pointer("/data/data/reason"))
        .or_else(|| doc.get("reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let message = doc
        .get("message")
        .or_else(|| doc.pointer("/data/message"))
        .or_else(|| doc.get("statusMessage"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (reason, message)
}

fn classify_login_error(status: u16, body: &[u8], password_secret: &str) -> LoginErrorPayload {
    let (reason, raw_msg) = parse_error_reason_and_message(body);
    let safe_msg = raw_msg.map(|m| Diagnostics::redact(&m, Some(password_secret)));

    if let Some(r) = reason.as_deref() {
        return match r {
            "TOTP_REQUIRED" => LoginErrorPayload::new(
                "TOTP_REQUIRED",
                safe_msg.unwrap_or_else(|| "请输入两步验证码".into()),
            ),
            "TOTP_INVALID" => LoginErrorPayload::new(
                "TOTP_INVALID",
                safe_msg.unwrap_or_else(|| "两步验证码不对".into()),
            ),
            "INVALID_CREDENTIALS" => LoginErrorPayload::new(
                "INVALID_CREDENTIALS",
                safe_msg.unwrap_or_else(|| "邮箱或密码不对".into()),
            ),
            "USER_LOCKED" => LoginErrorPayload::new(
                "USER_LOCKED",
                safe_msg.unwrap_or_else(|| "密码错误次数太多，请 15 分钟后再试或找回密码".into()),
            ),
            "USER_DISABLED" => LoginErrorPayload::new(
                "USER_DISABLED",
                safe_msg.unwrap_or_else(|| "账号已停用，请联系客服".into()),
            ),
            "PRIVILEGED_ACCOUNT" => LoginErrorPayload::new(
                "PRIVILEGED_ACCOUNT",
                safe_msg.unwrap_or_else(|| "这个账号不能登录官网".into()),
            ),
            other => LoginErrorPayload::new(
                other,
                safe_msg.unwrap_or_else(|| format!("登录失败（HTTP {status}）")),
            ),
        };
    }

    match status {
        400 => LoginErrorPayload::new(
            "INVALID_CREDENTIALS",
            safe_msg.unwrap_or_else(|| "邮箱或密码不对".into()),
        ),
        401 => LoginErrorPayload::new(
            "INVALID_CREDENTIALS",
            safe_msg.unwrap_or_else(|| "登录已失效，请重新登录".into()),
        ),
        403 => LoginErrorPayload::new(
            "FORBIDDEN",
            safe_msg.unwrap_or_else(|| "该账号无法登录".into()),
        ),
        429 => LoginErrorPayload::new(
            "RATE_LIMITED",
            safe_msg.unwrap_or_else(|| "尝试过于频繁，请稍后再试".into()),
        ),
        _ => LoginErrorPayload::new(
            "OTHER",
            safe_msg.unwrap_or_else(|| format!("官网服务暂时不可用（HTTP {status}），请稍后重试")),
        ),
    }
}

async fn best_effort_logout(client: &Client, site_root: &str, origin: &str) {
    let url = format!("{}/api/auth/logout", site_root.trim_end_matches('/'));
    let _ = client
        .post(url)
        .header("Origin", origin)
        .json(&json!({}))
        .send()
        .await;
}

/// 通过 C 端官网邮箱+密码登录并自动拉取用户专属 API Key，完成后立即注销临时网页会话。
pub async fn login_and_fetch_api_key(
    req: &EmailLoginRequest,
    log: &Diagnostics,
) -> Result<WebsiteAuthResult, LoginErrorPayload> {
    let site_root = effective_website_root();
    login_and_fetch_api_key_with_base(req, &site_root, log).await
}

pub async fn login_and_fetch_api_key_with_base(
    req: &EmailLoginRequest,
    site_root: &str,
    log: &Diagnostics,
) -> Result<WebsiteAuthResult, LoginErrorPayload> {
    exchange_login(req, site_root, log, LoginPurpose::Install).await
}

#[derive(PartialEq)]
enum LoginPurpose {
    Install,
    Feedback,
}

/// 仅供登录页显式提交反馈。独立 Cookie 容器与内存日志，不读取或保存安装器账号。
pub(crate) async fn feedback_key(
    req: &EmailLoginRequest,
    site_root: &str,
) -> Result<Zeroizing<String>, LoginErrorPayload> {
    let result = exchange_login(req, site_root, &Diagnostics::in_memory(), LoginPurpose::Feedback)
        .await?;
    Ok(result.api_key)
}

async fn exchange_login(
    req: &EmailLoginRequest,
    site_root: &str,
    log: &Diagnostics,
    purpose: LoginPurpose,
) -> Result<WebsiteAuthResult, LoginErrorPayload> {
    let email = normalize_email(&req.email)?;
    let password = Zeroizing::new(req.password.clone());
    if password.is_empty() {
        return Err(LoginErrorPayload::new("INVALID_INPUT", "请输入密码"));
    }
    let totp = req
        .totp_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let base = site_root.trim().trim_end_matches('/');
    let origin = extract_origin(base)?;
    let mut client = build_auth_client(base, false)?;
    let masked_account = mask_email(&email);
    let started = Instant::now();

    // 1. POST /api/auth/login
    let login_url = format!("{base}/api/auth/login");
    let mut payload = json!({
        "email": email,
        "password": &*password,
        "remember": false,
    });
    if let Some(code) = &totp {
        payload["totpCode"] = json!(code);
    }

    let login_resp = match client
        .post(&login_url)
        .header("Origin", &origin)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(first_err) => {
            // 国内网络若残留失效系统代理导致连接官网失败，自动切直连客户端重试一次
            let direct_res = match build_auth_client(base, true) {
                Ok(direct_client) => {
                    match direct_client
                        .post(&login_url)
                        .header("Origin", &origin)
                        .json(&payload)
                        .send()
                        .await
                    {
                        Ok(resp) => {
                            client = direct_client;
                            Ok(resp)
                        }
                        Err(_) => Err(first_err),
                    }
                }
                Err(_) => Err(first_err),
            };
            direct_res.map_err(|e| {
                let reason = if e.is_timeout() {
                    "连接超时"
                } else if e.is_connect() {
                    "无法连接服务器"
                } else {
                    "网络异常"
                };
                log.record(
                    format!(
                        "[账号登录] POST /api/auth/login 失败 ({masked_account}, {reason}, {}ms)",
                        started.elapsed().as_millis()
                    ),
                    Some(&password),
                );
                LoginErrorPayload::new("NETWORK", format!("无法连接官网（{reason}），请检查网络后重试"))
            })?
        }
    };

    let login_status = login_resp.status();
    let login_code = login_status.as_u16();
    if login_status.is_redirection() {
        return Err(LoginErrorPayload::new(
            "NETWORK",
            "官网返回了异常重定向，已中止登录",
        ));
    }
    let login_body = read_bounded_body(login_resp).await?;
    if !login_status.is_success() {
        let err = classify_login_error(login_code, &login_body, &password);
        log.record(
            format!(
                "[账号登录] 校验未通过 ({masked_account}, HTTP {login_code}, code={})",
                err.code
            ),
            Some(&password),
        );
        return Err(err);
    }

    let result = authenticated_key(&client, base, &origin, &email, &password, log, purpose).await;
    // 查询失败、账号未开通或额度受限时，同样注销本次临时会话。
    best_effort_logout(&client, base, &origin).await;
    let result = result?;
    log.record(
        format!(
            "[账号登录] 官网邮箱验证通过并获取专属凭据 ({masked_account}，耗时 {}ms)",
            started.elapsed().as_millis()
        ),
        Some(&result.api_key),
    );
    Ok(result)
}

async fn authenticated_key(
    client: &Client,
    base: &str,
    origin: &str,
    email: &str,
    password: &str,
    log: &Diagnostics,
    purpose: LoginPurpose,
) -> Result<WebsiteAuthResult, LoginErrorPayload> {
    // 2. GET /api/console/home（检查用户信息与是否已激活 Key）
    let home_url = format!("{base}/api/console/home");
    let home_resp = client
        .get(&home_url)
        .send()
        .await
        .map_err(|_| {
            LoginErrorPayload::new("NETWORK", "登录成功但读取账号信息超时，请重试")
        })?;
    let home_status = home_resp.status();
    let home_body = read_bounded_body(home_resp).await?;
    if !home_status.is_success() {
        return Err(classify_login_error(
            home_status.as_u16(),
            &home_body,
            password,
        ));
    }

    let home_doc: Value = serde_json::from_slice(&home_body).unwrap_or(Value::Null);
    let resolved_email = home_doc
        .pointer("/user/email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(email)
        .to_owned();
    let nickname = ["/user/nickname", "/user/username", "/user/name"]
        .into_iter()
        .find_map(|ptr| {
            home_doc
                .pointer(ptr)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });

    if home_doc.get("key").is_none_or(Value::is_null) {
        log.record(
            format!("[账号登录] 账号尚未生成 API Key ({})", mask_email(email)),
            Some(password),
        );
        let notice = extract_server_notice(&home_doc, password)
            .unwrap_or_else(|| "该账号尚未开通模型钱包，请先前往官网充值".into());
        let action_path = extract_server_action_path(&home_doc)
            .unwrap_or_else(|| WALLET_RECHARGE_PATH.to_owned());
        return Err(LoginErrorPayload::with_action(
            "NO_API_KEY",
            notice,
            action_path,
        ));
    }

    // 反馈只验证本人账号与已有 Key，不触发安装规划或模型钱包刷新。
    if purpose == LoginPurpose::Install {
        // 2.5 POST /api/console/model-wallet（实时向平台同步模型钱包余额与订阅门禁，避免 60s 缓存误判；失败时回退 home 副本）
        let mut mw_doc_opt: Option<Value> = None;
        let mw_url = format!("{base}/api/console/model-wallet");
        if let Ok(mw_resp) = client
            .post(&mw_url)
            .header("Origin", origin)
            .json(&json!({}))
            .send()
            .await
        {
            if mw_resp.status().is_success() {
                if let Ok(mw_body) = read_bounded_body(mw_resp).await {
                    if let Ok(mw_doc) = serde_json::from_slice::<Value>(&mw_body) {
                        mw_doc_opt = Some(mw_doc);
                    }
                }
            }
        }
        if let LoginEligibilityDecision::Block {
            message,
            action_path,
            balance_e4,
            min_e4,
        } = evaluate_login_eligibility(&home_doc, mw_doc_opt.as_ref(), password)
        {
            let masked_account = mask_email(email);
            log.record(
                format!(
                    "[账号登录] 账号未满足安装门槛 ({masked_account}, balanceE4={:?}, minE4={min_e4}, actionPath={action_path})",
                    balance_e4
                ),
                Some(password),
            );
            return Err(LoginErrorPayload::with_action(
                "INSUFFICIENT_QUOTA",
                message,
                action_path,
            ));
        }
    }

    // 3. POST /api/console/key/reveal（按需获取完整明文 Key）
    let reveal_url = format!("{base}/api/console/key/reveal");
    let reveal_resp = client
        .post(&reveal_url)
        .header("Origin", origin)
        .json(&json!({}))
        .send()
        .await
        .map_err(|_| {
            LoginErrorPayload::new("NETWORK", "获取账号凭据超时，请重试")
        })?;

    let reveal_status = reveal_resp.status();
    let reveal_code = reveal_status.as_u16();
    let reveal_body = read_bounded_body(reveal_resp).await?;

    if reveal_code == 404 {
        return Err(LoginErrorPayload::with_action(
            "NO_API_KEY",
            "该账号尚未开通模型钱包，请先前往官网充值",
            WALLET_RECHARGE_PATH,
        ));
    }
    if !reveal_status.is_success() {
        return Err(classify_login_error(reveal_code, &reveal_body, password));
    }

    let reveal_doc: Value = serde_json::from_slice(&reveal_body)
        .map_err(|_| LoginErrorPayload::new("OTHER", "读取账号凭据格式异常，请稍后重试"))?;
    let raw_key = reveal_doc
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| LoginErrorPayload::new("OTHER", "未能获取账号凭据，请稍后重试"))?;

    let validated_key = validate_api_key(raw_key)
        .map_err(|msg| LoginErrorPayload::new("OTHER", msg))?;
    Ok(WebsiteAuthResult {
        email: resolved_email,
        nickname,
        api_key: validated_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String, String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers_text = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers_text.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }
        let end = header_end.unwrap_or(buf.len());
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let body = String::from_utf8_lossy(&buf[end..]).into_owned();
        let mut lines = head.lines();
        let req_line = lines.next().unwrap_or("");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let path = parts.next().unwrap_or("").to_owned();
        (method, path, head, body)
    }

    async fn write_http_json(
        socket: &mut tokio::net::TcpStream,
        status: u16,
        extra_headers: &[(&str, &str)],
        body: &str,
    ) {
        let mut raw = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        raw.push_str("\r\n");
        raw.push_str(body);
        let _ = socket.write_all(raw.as_bytes()).await;
    }

    #[test]
    fn website_url_whitelist_allows_known_paths_and_rejects_arbitrary_urls() {
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", None).unwrap(),
            "https://www.token-matrix.com"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com/", Some("register")).unwrap(),
            "https://www.token-matrix.com/register"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some("/console/center")).unwrap(),
            "https://www.token-matrix.com/console/center"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some(WALLET_RECHARGE_PATH)).unwrap(),
            "https://www.token-matrix.com/console/wallet?from=installer"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some("wallet?from=installer")).unwrap(),
            "https://www.token-matrix.com/console/wallet?from=installer"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some(SUBSCRIPTION_PATH)).unwrap(),
            "https://www.token-matrix.com/console/subscription"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some(SUBSCRIPTION_INSTALLER_PATH)).unwrap(),
            "https://www.token-matrix.com/console/subscription?from=installer"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some("subscription")).unwrap(),
            "https://www.token-matrix.com/console/subscription"
        );
        assert_eq!(
            resolve_website_url_with_root("https://www.token-matrix.com", Some("subscription?from=installer")).unwrap(),
            "https://www.token-matrix.com/console/subscription?from=installer"
        );
        assert!(resolve_website_url_with_root("https://www.token-matrix.com", Some("/console/subscription?from=evil")).is_err());
        assert!(resolve_website_url_with_root("https://www.token-matrix.com", Some("/console/subscription/../admin")).is_err());
        assert!(resolve_website_url_with_root("https://www.token-matrix.com", Some("/console/wallet?from=evil")).is_err());
        assert!(resolve_website_url_with_root("https://www.token-matrix.com", Some("//evil.test")).is_err());
        assert!(resolve_website_url_with_root("https://www.token-matrix.com", Some("https://evil.test")).is_err());
        assert!(resolve_website_url_with_root("https://www.token-matrix.com", Some("/admin")).is_err());
    }

    #[test]
    fn sanitize_installer_action_path_accepts_whitelisted_console_paths_and_rejects_malicious_urls() {
        assert_eq!(
            sanitize_installer_action_path(Some("/console/subscription")).as_deref(),
            Some("/console/subscription")
        );
        assert_eq!(
            sanitize_installer_action_path(Some(" /console/subscription?from=installer ")).as_deref(),
            Some("/console/subscription?from=installer")
        );
        assert_eq!(
            sanitize_installer_action_path(Some("/console/wallet?from=installer")).as_deref(),
            Some("/console/wallet?from=installer")
        );
        assert_eq!(
            sanitize_installer_action_path(Some("/console/center")).as_deref(),
            Some("/console/center")
        );

        for malicious in [
            "https://evil.example/console/subscription",
            "http://127.0.0.1/console/wallet",
            "//evil.example/console/subscription",
            "/console/subscription?from=evil",
            "/console/subscription?from=installer&next=https://evil.example",
            "/console/subscription/../admin",
            "/console/wallet/../admin",
            "/admin",
            "javascript:alert(1)",
            "console/subscription",
            "",
            "   ",
        ] {
            assert_eq!(
                sanitize_installer_action_path(Some(malicious)),
                None,
                "malicious action_path must be rejected: {malicious}"
            );
        }
    }

    #[tokio::test]
    async fn login_feedback_uses_only_the_fresh_account_and_logs_out_before_sending() {
        use crate::feedback::{FeedbackRequest, submit_login_feedback};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = format!("{root}/v1/feedback");
        let server = tokio::spawn(async move {
            // 普通登录、密码错误、两步码失效、无 Key、重新核验成功。不得读取旧凭据代发。
            // 统一反馈接口返回 404 时无缝回退至 /v1/feedback，且两路均不得附带网页 Cookie 或明文密钥。
            for (step, expected_path) in [
                "/api/auth/login", "/api/console/home", "/api/console/model-wallet", "/api/auth/logout",
                "/api/auth/login", "/api/auth/login",
                "/api/auth/login", "/api/console/home", "/api/auth/logout",
                "/api/auth/login", "/api/console/home", "/api/console/key/reveal", "/api/auth/logout",
                "/api/installer/feedback",
                "/v1/feedback",
            ].iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (method, path, headers, body) = read_http_request(&mut socket).await;
                assert_eq!(&path, expected_path);
                assert_eq!(method, if path == "/api/console/home" { "GET" } else { "POST" });
                let headers = headers.to_ascii_lowercase();
                if path == "/api/auth/login" {
                    assert!(!headers.contains("cookie:"));
                    let params: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(params["remember"], false);
                    if step == 4 || step == 5 {
                        let reason = if step == 4 { "INVALID_CREDENTIALS" } else { "TOTP_INVALID" };
                        let err = json!({"reason":reason}).to_string();
                        write_http_json(&mut socket, 401, &[], &err).await;
                        continue;
                    }
                    if step == 9 {
                        assert!(params["totpCode"] == "123456");
                    }
                    let session = format!("session=fixture{step}; Path=/; HttpOnly");
                    write_http_json(&mut socket, 200, &[("Set-Cookie", &session)], "{}").await;
                } else if path == "/api/installer/feedback" {
                    assert!(!headers.contains("cookie:"));
                    assert!(headers.lines().any(|l| {
                        l.starts_with("authorization:") && l.ends_with("fixture-only-current")
                    }));
                    for secret in ["fixture-only-current", "fixture-only-other", "pass-for-test", "123456", "session=", "@"] {
                        assert!(!body.contains(secret));
                    }
                    write_http_json(&mut socket, 404, &[], r#"{"error":"not_found"}"#).await;
                } else if path == "/v1/feedback" {
                    assert!(!headers.contains("cookie:"));
                    assert!(headers.lines().any(|l| {
                        l.starts_with("authorization:") && l.ends_with("fixture-only-current")
                    }));
                    for secret in ["fixture-only-current", "fixture-only-other", "pass-for-test", "123456", "session=", "@"] {
                        assert!(!body.contains(secret));
                    }
                    let report: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(report["stage"], "catalog");
                    assert_eq!(report["categories"], json!(["密钥与权限"]));
                    assert!(report["description"].as_str().unwrap().contains("登录反馈"));
                    write_http_json(&mut socket, 201, &[], r#"{"id":"00000000-0000-4000-8000-000000000004"}"#).await;
                } else {
                    let session = if step < 4 { 0 } else if step < 9 { 6 } else { 9 };
                    assert!(headers.contains(&format!("cookie: session=fixture{session}")));
                    assert!(!headers.contains("authorization:"));
                    let reply = match step {
                        7 => r#"{"key":null}"#,
                        1 | 2 | 10 => r#"{"key":{},"installerEligible":false,"modelWallet":{"balanceE4":0}}"#,
                        11 => r#"{"key":"fixture-only-current"}"#,
                        _ => "{}",
                    };
                    write_http_json(&mut socket, 200, &[], reply).await;
                }
            }
        });
        let mut login = EmailLoginRequest {
            email: ["fixture", "example.invalid"].join("@"),
            password: "pass-for-test".into(),
            totp_code: None,
        };
        let err = login_and_fetch_api_key_with_base(&login, &root, &Diagnostics::in_memory())
            .await.unwrap_err();
        assert_eq!(err.code, "INSUFFICIENT_QUOTA");
        let request: FeedbackRequest = serde_json::from_value(json!({
            "platform":null, "categories":["密钥与权限"],
            "description":"登录反馈 pass-for-test 123456 fixture-only-current",
            "apiKeyOverride":"fixture-only-other",
        })).unwrap();
        assert!(request.api_key_override.is_none());
        for (code, totp) in [("INVALID_CREDENTIALS", None), ("TOTP_INVALID", Some("000000")), ("NO_API_KEY", None)] {
            login.totp_code = totp.map(String::from);
            let error = submit_login_feedback(&login, request.clone(), &root, &endpoint)
                .await.unwrap_err();
            assert_eq!(error.code, code);
        }
        login.totp_code = Some("123456".into());
        let receipt = submit_login_feedback(&login, request, &root, &endpoint).await.unwrap();
        assert_eq!(receipt.id, "00000000-0000-4000-8000-000000000004");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn email_login_exchanges_cookie_for_api_key_and_logs_out_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());
        let expected_origin = site_root.clone();
        let logged_out = Arc::new(AtomicBool::new(false));
        let logged_out_srv = Arc::clone(&logged_out);

        let server = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (method, path, headers, body) = read_http_request(&mut sock).await;
                let has_origin = headers
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case(&format!("origin: {expected_origin}")));
                let has_cookie = headers
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("cookie:") && l.contains("sid=mock-session-token"));

                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        assert!(has_origin, "login must send matching Origin header");
                        let doc: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(doc["email"], "alice@example.com");
                        assert_eq!(doc["password"], "SecretPass123!");
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=mock-session-token; Path=/; HttpOnly; SameSite=Lax")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        assert!(has_cookie, "home must carry session cookie");
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"alice@example.com","nickname":"Alice"},"key":{"masked":"sk-tm••••••••abcd"},"modelWallet":{"balanceFen":1000,"balanceE4":100000}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        assert!(has_origin, "model-wallet refresh must send matching Origin header");
                        assert!(has_cookie, "model-wallet refresh must carry session cookie");
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"modelWallet":{"balanceFen":1000,"balanceE4":100000}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/key/reveal") => {
                        assert!(has_origin, "reveal must send matching Origin header");
                        assert!(has_cookie, "reveal must carry session cookie");
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"key":"sk-tm-secret-revealed-key-9988"}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        assert!(has_origin, "logout must send matching Origin header");
                        logged_out_srv.store(true, Ordering::SeqCst);
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        });

        let log = Diagnostics::in_memory();
        let result = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: " Alice@Example.com ".into(),
                password: "SecretPass123!".into(),
                totp_code: None,
            },
            &site_root,
            &log,
        )
        .await
        .expect("login should succeed");

        server.await.unwrap();
        assert_eq!(result.email, "alice@example.com");
        assert_eq!(result.nickname.as_deref(), Some("Alice"));
        assert_eq!(&*result.api_key, "sk-tm-secret-revealed-key-9988");
        assert!(logged_out.load(Ordering::SeqCst), "temporary web session must be logged out");

        let joined_logs = log.snapshot().join("\n");
        assert!(!joined_logs.contains("SecretPass123!"));
        assert!(!joined_logs.contains("sk-tm-secret-revealed-key-9988"));
    }

    #[tokio::test]
    async fn email_login_surfaces_totp_required_and_no_api_key_action() {
        // Case 1: TOTP_REQUIRED
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());
        let srv1 = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            write_http_json(
                &mut sock,
                400,
                &[],
                r#"{"statusCode":400,"message":"请输入两步验证码","data":{"reason":"TOTP_REQUIRED"}}"#,
            )
            .await;
        });

        let log = Diagnostics::in_memory();
        let err = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "bob@example.com".into(),
                password: "MyPassword!99".into(),
                totp_code: None,
            },
            &site_root,
            &log,
        )
        .await
        .unwrap_err();
        srv1.await.unwrap();
        assert_eq!(err.code, "TOTP_REQUIRED");
        assert_eq!(err.message, "请输入两步验证码");
        assert!(!log.snapshot().join("\n").contains("MyPassword!99"));

        // Case 2: Account has not created an API key yet (home.key == null)
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let site_root2 = format!("http://127.0.0.1:{}", addr2.port());
        let srv2 = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener2.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=no-key-sess; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"new@example.com"},"key":null}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected: {other:?}"),
                }
            }
        });

        let err2 = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "new@example.com".into(),
                password: "Password123".into(),
                totp_code: None,
            },
            &site_root2,
            &log,
        )
        .await
        .unwrap_err();
        srv2.await.unwrap();
        assert_eq!(err2.code, "NO_API_KEY");
        assert_eq!(err2.action_path.as_deref(), Some(WALLET_RECHARGE_PATH));
    }

    #[tokio::test]
    async fn email_login_enforces_ten_yuan_live_model_wallet_minimum() {
        // Case 1: home 副本显示 ¥15，但实时刷新已消费到 ¥9.9999 (99999 e4 < 100000 e4) -> 必须拦截并指向充值页，绝不显示 ¥10.00
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());
        let logged_out = Arc::new(AtomicBool::new(false));
        let logged_out_srv = Arc::clone(&logged_out);
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=low-bal; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"low@example.com"},"key":{"masked":"sk-tm••••1234"},"modelWallet":{"balanceFen":1500,"balanceE4":150000}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"modelWallet":{"balanceFen":999,"balanceE4":99999}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        logged_out_srv.store(true, Ordering::SeqCst);
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected request when balance < ¥10: {other:?}"),
                }
            }
        });

        let log = Diagnostics::in_memory();
        let err = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "low@example.com".into(),
                password: "Password123".into(),
                totp_code: None,
            },
            &site_root,
            &log,
        )
        .await
        .unwrap_err();
        srv.await.unwrap();
        assert_eq!(err.code, "INSUFFICIENT_QUOTA");
        assert_eq!(err.action_path.as_deref(), Some(WALLET_RECHARGE_PATH));
        assert!(err.message.contains("¥9.99"), "got: {}", err.message);
        assert!(err.message.contains("¥10"), "got: {}", err.message);
        assert!(logged_out.load(Ordering::SeqCst));

        // Case 2: 余额为 0 且 model-wallet 502 时回退 home 副本同样拦截
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let site_root2 = format!("http://127.0.0.1:{}", addr2.port());
        let srv2 = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener2.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=zero-bal; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"zero@example.com"},"key":{"masked":"sk-tm••••1234"},"modelWallet":{"balanceFen":0,"balanceE4":0}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        write_http_json(&mut sock, 502, &[], r#"{"message":"temporarily unavailable"}"#).await;
                    }
                    ("POST", "/api/auth/logout") => {
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected: {other:?}"),
                }
            }
        });

        let err2 = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "zero@example.com".into(),
                password: "Password123".into(),
                totp_code: None,
            },
            &site_root2,
            &log,
        )
        .await
        .unwrap_err();
        srv2.await.unwrap();
        assert_eq!(err2.code, "INSUFFICIENT_QUOTA");
        assert_eq!(err2.action_path.as_deref(), Some(WALLET_RECHARGE_PATH));
        assert!(err2.message.contains("¥10"), "got: {}", err2.message);
    }

    #[tokio::test]
    async fn email_login_allows_pure_subscription_zero_balance_account() {
        // Case 1: home 与 model-wallet 返回按量钱包 ¥0，但 installerEligible=true 且 subscription.active=true -> 直接放行登录
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());
        let logged_out = Arc::new(AtomicBool::new(false));
        let logged_out_srv = Arc::clone(&logged_out);

        let srv = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=sub-only; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"sub@example.com","nickname":"SubUser"},"key":{"masked":"sk-tm••••8888"},"modelWallet":{"balanceFen":0,"balanceE4":0},"installerEligible":true,"subscription":{"active":true,"planName":"Pro 订阅","status":"active","expiresAt":"2027-01-27T00:00:00Z"}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"modelWallet":{"balanceFen":0,"balanceE4":0},"installerEligible":true,"subscription":{"active":true,"planName":"Pro 订阅","status":"active","expiresAt":"2027-01-27T00:00:00Z"}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/key/reveal") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"key":"sk-tm-sub-zero-balance-key-2026"}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        logged_out_srv.store(true, Ordering::SeqCst);
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        });

        let log = Diagnostics::in_memory();
        let res = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "sub@example.com".into(),
                password: "Password123!".into(),
                totp_code: None,
            },
            &site_root,
            &log,
        )
        .await
        .expect("pure subscription account with ¥0 wallet balance must pass login");
        srv.await.unwrap();
        assert_eq!(&*res.api_key, "sk-tm-sub-zero-balance-key-2026");
        assert!(logged_out.load(Ordering::SeqCst));

        // Case 2: model-wallet 502 时回退 home.subscription.active=true（无 installerEligible 字段）且 ¥0 余额 -> 同样放行
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let site_root2 = format!("http://127.0.0.1:{}", addr2.port());
        let srv2 = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener2.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=sub-home-fallback; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"sub2@example.com"},"key":{"masked":"sk-tm••••7777"},"modelWallet":{"balanceFen":0,"balanceE4":0},"subscription":{"active":true,"planName":"Pro 订阅","status":"active"}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        write_http_json(&mut sock, 502, &[], r#"{"message":"temporarily unavailable"}"#).await;
                    }
                    ("POST", "/api/console/key/reveal") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"key":"sk-tm-sub-home-fallback-key-2026"}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        });

        let res2 = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "sub2@example.com".into(),
                password: "Password123!".into(),
                totp_code: None,
            },
            &site_root2,
            &log,
        )
        .await
        .expect("subscription.active=true on home fallback must pass login");
        srv2.await.unwrap();
        assert_eq!(&*res2.api_key, "sk-tm-sub-home-fallback-key-2026");
    }

    #[tokio::test]
    async fn email_login_respects_explicit_installer_eligible_false_and_rejects_malicious_action_path() {
        // Case 1: 服务端明确 installerEligible=false，带安全相对路径 /console/subscription?from=installer 与自定义 notice
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=ineligible-sub; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"need-sub@example.com"},"key":{"masked":"sk-tm••••1111"},"modelWallet":{"balanceFen":0,"balanceE4":0},"installerEligible":true,"subscription":{"active":true}}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        // 实时刷新明确 installerEligible=false（覆盖过期的 home 缓存）
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"modelWallet":{"balanceFen":0,"balanceE4":0},"installerEligible":false,"subscription":null,"notice":"订阅已到期，请前往官网续订或充值满 ¥10 后继续","actionPath":"/console/subscription?from=installer"}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected request when installerEligible=false: {other:?}"),
                }
            }
        });

        let log = Diagnostics::in_memory();
        let err = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "need-sub@example.com".into(),
                password: "Password123!".into(),
                totp_code: None,
            },
            &site_root,
            &log,
        )
        .await
        .unwrap_err();
        srv.await.unwrap();
        assert_eq!(err.code, "INSUFFICIENT_QUOTA");
        assert_eq!(err.message, "订阅已到期，请前往官网续订或充值满 ¥10 后继续");
        assert_eq!(err.action_path.as_deref(), Some(SUBSCRIPTION_INSTALLER_PATH));

        // Case 2: 服务端返回恶意 actionPath（外链）时必须拒收并安全回退 WALLET_RECHARGE_PATH
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let site_root2 = format!("http://127.0.0.1:{}", addr2.port());
        let srv2 = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener2.accept().await.unwrap();
                let (method, path, _, _) = read_http_request(&mut sock).await;
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/auth/login") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[("Set-Cookie", "sid=evil-path; Path=/; HttpOnly")],
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/console/home") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"user":{"email":"evil@example.com"},"key":{"masked":"sk-tm••••2222"},"modelWallet":{"balanceFen":0,"balanceE4":0},"installerEligible":false,"notice":"请先前往官网开通订阅或充值","actionPath":"https://evil.example/phish"}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/console/model-wallet") => {
                        write_http_json(
                            &mut sock,
                            200,
                            &[],
                            r#"{"modelWallet":{"balanceFen":0,"balanceE4":0},"installerEligible":false,"actionPath":"//evil.example/console/subscription"}"#,
                        )
                        .await;
                    }
                    ("POST", "/api/auth/logout") => {
                        write_http_json(&mut sock, 200, &[], r#"{"ok":true}"#).await;
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        });

        let err2 = login_and_fetch_api_key_with_base(
            &EmailLoginRequest {
                email: "evil@example.com".into(),
                password: "Password123!".into(),
                totp_code: None,
            },
            &site_root2,
            &log,
        )
        .await
        .unwrap_err();
        srv2.await.unwrap();
        assert_eq!(err2.code, "INSUFFICIENT_QUOTA");
        assert_eq!(err2.message, "请先前往官网开通订阅或充值");
        assert_eq!(err2.action_path.as_deref(), Some(WALLET_RECHARGE_PATH));
    }

    #[test]
    fn explicit_installer_eligible_false_blocks_even_when_subscription_active_is_true() {
        // 防风控绕过：当同一响应同时存在 installerEligible=false 与 subscription.active=true 时，
        // 显式 installerEligible=false 必须优先拦截，不能被 subscription.active=true 绕过。
        let home_with_active_sub = json!({
            "modelWallet": { "balanceE4": 0 },
            "installerEligible": false,
            "subscription": { "active": true, "planName": "Pro 订阅" },
            "notice": "账号暂受风控限制，请前往官网工作台查看",
            "actionPath": "/console/subscription?from=installer"
        });
        assert_eq!(
            evaluate_login_eligibility(&home_with_active_sub, None, "pw"),
            LoginEligibilityDecision::Block {
                message: "账号暂受风控限制，请前往官网工作台查看".into(),
                action_path: SUBSCRIPTION_INSTALLER_PATH.into(),
                balance_e4: Some(0),
                min_e4: INSTALL_MIN_BALANCE_E4,
            }
        );

        let home_ok = json!({
            "modelWallet": { "balanceE4": 500_000 },
            "installerEligible": true,
            "subscription": { "active": true }
        });
        let mw_blocked = json!({
            "modelWallet": { "balanceE4": 500_000 },
            "installerEligible": false,
            "subscription": { "active": true },
            "notice": "实时校验拒绝放行",
            "actionPath": "/console/center"
        });
        assert_eq!(
            evaluate_login_eligibility(&home_ok, Some(&mw_blocked), "pw"),
            LoginEligibilityDecision::Block {
                message: "实时校验拒绝放行".into(),
                action_path: "/console/center".into(),
                balance_e4: Some(500_000),
                min_e4: INSTALL_MIN_BALANCE_E4,
            }
        );
    }
}
