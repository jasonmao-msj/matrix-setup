use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub const DEFAULT_GATEWAY_URL: &str = "https://token-matrix.com";
pub const DEFAULT_SITE_URL: &str = "https://www.token-matrix.com";
pub const PROXY_PLACEHOLDER: &str = "PROXY_MANAGED";

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredentials {
    pub gateway_base_url: String,
    pub site_url: String,
    pub api_key: Option<String>,
    pub source: String,
}

impl fmt::Debug for ResolvedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredentials")
            .field("gateway_base_url", &self.gateway_base_url)
            .field("site_url", &self.site_url)
            .field("has_api_key", &self.api_key.as_ref().is_some_and(|k| !k.is_empty()))
            .field("source", &self.source)
            .finish()
    }
}

impl ResolvedCredentials {
    pub fn has_api_key(&self) -> bool {
        self.api_key.as_deref().is_some_and(|k| !k.trim().is_empty())
    }

    pub fn api_key_required(&self) -> Result<&str, String> {
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                "No Token Matrix API key found in environment or local CLI configs \
                 (~/.grok/config.toml, ~/.codex/config.toml, ~/.claude/settings.json, ~/.gemini/config/config.json). \
                 Run Token Matrix Setup Assistant to configure your credentials."
                    .to_string()
            })
    }

    pub fn self_check_json(&self) -> Value {
        let has_key = self.has_api_key();
        serde_json::json!({
            "ok": has_key,
            "version": env!("CARGO_PKG_VERSION"),
            "credentialSource": self.source,
            "gatewayBaseUrl": self.gateway_base_url,
            "siteUrl": self.site_url,
            "hasApiKey": has_key,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ConfigDirs {
    pub grok_dir: PathBuf,
    pub codex_dir: PathBuf,
    pub claude_dir: PathBuf,
    pub agy_dir: PathBuf,
}

impl ConfigDirs {
    pub fn from_env(env: &dyn EnvLookup) -> Option<Self> {
        let home = resolve_home_dir(env)?;
        Some(Self::from_home(&home))
    }

    pub fn from_home(home: &Path) -> Self {
        let mut dirs = Self {
            grok_dir: home.join(".grok"),
            codex_dir: home.join(".codex"),
            claude_dir: home.join(".claude"),
            agy_dir: home.join(".gemini").join("config"),
        };

        let cc_settings_path = home.join(".cc-switch").join("settings.json");
        if let Ok(raw) = fs::read_to_string(&cc_settings_path)
            && let Ok(doc) = serde_json::from_str::<Value>(&raw)
        {
            if let Some(p) = read_override_dir(&doc, "grokConfigDir", home) {
                dirs.grok_dir = p;
            }
            if let Some(p) = read_override_dir(&doc, "codexConfigDir", home) {
                dirs.codex_dir = p;
            }
            if let Some(p) = read_override_dir(&doc, "claudeConfigDir", home) {
                dirs.claude_dir = p;
            }
            if let Some(p) = read_override_dir(&doc, "agyConfigDir", home) {
                dirs.agy_dir = p;
            }
        }

        dirs
    }
}

pub trait EnvLookup {
    fn get(&self, key: &str) -> Option<String>;
}

pub struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

#[cfg(test)]
#[derive(Default)]
pub struct MapEnv(pub std::collections::BTreeMap<String, String>);

#[cfg(test)]
impl EnvLookup for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

pub fn resolve_credentials() -> ResolvedCredentials {
    resolve_credentials_with_env(&ProcessEnv)
}

pub fn resolve_credentials_with_env(env: &dyn EnvLookup) -> ResolvedCredentials {
    let explicit_gateway = non_empty_env(env, "TM_MEDIA_GATEWAY_URL");
    let explicit_site = non_empty_env(env, "TM_MEDIA_SITE_URL");

    // 1. Explicit env override: TM_MEDIA_API_KEY
    if let Some(key) = valid_secret_env(env, "TM_MEDIA_API_KEY") {
        let gateway = normalize_gateway_url(
            explicit_gateway.as_deref().unwrap_or(DEFAULT_GATEWAY_URL),
        );
        let site = resolve_site_url(&gateway, explicit_site.as_deref());
        return ResolvedCredentials {
            gateway_base_url: gateway,
            site_url: site,
            api_key: Some(key),
            source: "env:TM_MEDIA_API_KEY".to_string(),
        };
    }

    if let Some(dirs) = ConfigDirs::from_env(env) {
        // 2. ~/.grok/config.toml
        if let Some((base_url, api_key)) = read_grok_credentials(&dirs.grok_dir.join("config.toml"))
        {
            let gateway = normalize_gateway_url(explicit_gateway.as_deref().unwrap_or(&base_url));
            let site = resolve_site_url(&gateway, explicit_site.as_deref());
            return ResolvedCredentials {
                gateway_base_url: gateway,
                site_url: site,
                api_key: Some(api_key),
                source: "grok:config.toml".to_string(),
            };
        }

        // 3. ~/.codex/config.toml
        if let Some((base_url, api_key)) =
            read_codex_credentials(&dirs.codex_dir.join("config.toml"))
        {
            let gateway = normalize_gateway_url(explicit_gateway.as_deref().unwrap_or(&base_url));
            let site = resolve_site_url(&gateway, explicit_site.as_deref());
            return ResolvedCredentials {
                gateway_base_url: gateway,
                site_url: site,
                api_key: Some(api_key),
                source: "codex:config.toml".to_string(),
            };
        }

        // 4. ~/.claude/settings.json
        if let Some((base_url, api_key)) =
            read_claude_credentials(&dirs.claude_dir.join("settings.json"))
        {
            let gateway = normalize_gateway_url(explicit_gateway.as_deref().unwrap_or(&base_url));
            let site = resolve_site_url(&gateway, explicit_site.as_deref());
            return ResolvedCredentials {
                gateway_base_url: gateway,
                site_url: site,
                api_key: Some(api_key),
                source: "claude:settings.json".to_string(),
            };
        }

        // 5. ~/.gemini/config/config.json
        if let Some((base_url, api_key)) = read_agy_credentials(&dirs.agy_dir.join("config.json")) {
            let gateway = normalize_gateway_url(explicit_gateway.as_deref().unwrap_or(&base_url));
            let site = resolve_site_url(&gateway, explicit_site.as_deref());
            return ResolvedCredentials {
                gateway_base_url: gateway,
                site_url: site,
                api_key: Some(api_key),
                source: "antigravity:config.json".to_string(),
            };
        }
    }

    // 6. Fallback env vars
    for key_var in [
        "TOKEN_MATRIX_API_KEY",
        "OPENAI_API_KEY",
        "XAI_API_KEY",
        "ANTHROPIC_API_KEY",
    ] {
        if let Some(key) = valid_secret_env(env, key_var) {
            let base = explicit_gateway
                .clone()
                .or_else(|| non_empty_env(env, "OPENAI_BASE_URL"))
                .or_else(|| non_empty_env(env, "XAI_BASE_URL"))
                .or_else(|| non_empty_env(env, "ANTHROPIC_BASE_URL"))
                .unwrap_or_else(|| DEFAULT_GATEWAY_URL.to_string());
            let gateway = normalize_gateway_url(&base);
            let site = resolve_site_url(&gateway, explicit_site.as_deref());
            return ResolvedCredentials {
                gateway_base_url: gateway,
                site_url: site,
                api_key: Some(key),
                source: format!("env:{key_var}"),
            };
        }
    }

    let gateway = normalize_gateway_url(explicit_gateway.as_deref().unwrap_or(DEFAULT_GATEWAY_URL));
    let site = resolve_site_url(&gateway, explicit_site.as_deref());
    ResolvedCredentials {
        gateway_base_url: gateway,
        site_url: site,
        api_key: None,
        source: "none".to_string(),
    }
}

pub fn redact_secret(text: &str, secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    let mut out = text.replace(trimmed, "[REDACTED]");
    if trimmed.len() >= 6 {
        let escaped = trimmed.replace('/', "\\/");
        if escaped != trimmed {
            out = out.replace(&escaped, "[REDACTED]");
        }
        let encoded = simple_percent_encode(trimmed);
        if encoded != trimmed {
            out = out.replace(&encoded, "[REDACTED]");
        }
    }
    out
}

pub fn redact_optional_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(s) => redact_secret(text, s),
        None => text.to_string(),
    }
}

pub fn normalize_gateway_url(raw: &str) -> String {
    let mut url = raw.trim().trim_end_matches('/').to_string();
    if let Some(stripped) = strip_suffix_ci(&url, "/v1") {
        url = stripped.trim_end_matches('/').to_string();
    }
    if url.is_empty() {
        DEFAULT_GATEWAY_URL.to_string()
    } else {
        url
    }
}

pub fn resolve_site_url(gateway_base_url: &str, explicit_site_url: Option<&str>) -> String {
    if let Some(explicit) = explicit_site_url.map(str::trim).filter(|s| !s.is_empty()) {
        return explicit.trim_end_matches('/').to_string();
    }

    let Some((scheme, authority, host, _port)) = parse_url_origin(gateway_base_url) else {
        return DEFAULT_SITE_URL.to_string();
    };

    if is_loopback_host(&host) {
        return format!("{scheme}://{authority}");
    }

    let host_lower = host.to_ascii_lowercase();
    if host_lower == "token-matrix.com" || host_lower == "www.token-matrix.com" {
        return DEFAULT_SITE_URL.to_string();
    }

    format!("{scheme}://{authority}")
}

pub fn is_loopback_url(url: &str) -> bool {
    parse_url_origin(url).is_some_and(|(_, _, host, _)| is_loopback_host(&host))
}

pub fn same_origin(a: &str, b: &str) -> bool {
    let (Some((sa, _, ha, pa)), Some((sb, _, hb, pb))) =
        (parse_url_origin(a), parse_url_origin(b))
    else {
        return false;
    };
    let eff_a = pa.unwrap_or(if sa.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    });
    let eff_b = pb.unwrap_or(if sb.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    });
    sa.eq_ignore_ascii_case(&sb) && ha.eq_ignore_ascii_case(&hb) && eff_a == eff_b
}

pub fn is_loopback_host(host: &str) -> bool {
    let clean = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    clean == "127.0.0.1" || clean == "localhost" || clean == "::1"
}

fn parse_url_origin(raw: &str) -> Option<(String, String, String, Option<u16>)> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    // Strip userinfo if present.
    let host_port = authority.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(authority);
    let (host, port) = if host_port.starts_with('[') {
        let close = host_port.find(']')?;
        let h = &host_port[..=close];
        let after = &host_port[close + 1..];
        let p = if let Some(p_str) = after.strip_prefix(':') {
            Some(p_str.parse::<u16>().ok()?)
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        (h.to_string(), p)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        if p_str.chars().all(|c| c.is_ascii_digit()) && !p_str.is_empty() {
            (h.to_string(), Some(p_str.parse::<u16>().ok()?))
        } else {
            (host_port.to_string(), None)
        }
    } else {
        (host_port.to_string(), None)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme_lower, host_port.to_string(), host, port))
}

pub fn current_home_dir() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("TM_MEDIA_HOME") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir()
}

fn resolve_home_dir(env: &dyn EnvLookup) -> Option<PathBuf> {
    if let Some(custom) = non_empty_env(env, "TM_MEDIA_HOME") {
        return Some(PathBuf::from(custom));
    }
    dirs::home_dir()
}

fn read_override_dir(doc: &Value, key: &str, home: &Path) -> Option<PathBuf> {
    let raw = doc.get(key)?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(expand_tilde(raw, home))
}

fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn non_empty_env(env: &dyn EnvLookup, key: &str) -> Option<String> {
    env.get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn valid_secret_env(env: &dyn EnvLookup, key: &str) -> Option<String> {
    let raw = non_empty_env(env, key)?;
    valid_secret_str(&raw)
}

fn valid_secret_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == PROXY_PLACEHOLDER {
        return None;
    }
    Some(trimmed.to_string())
}

fn valid_url_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if parse_url_origin(trimmed).is_some() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn read_grok_credentials(path: &Path) -> Option<(String, String)> {
    let raw = fs::read_to_string(path).ok()?;
    let doc: toml_edit::DocumentMut = raw.parse().ok()?;
    let model_table = doc.get("model")?.as_table()?;

    let default_name = doc
        .get("models")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("default"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(name) = default_name
        && let Some(entry) = model_table.get(name).and_then(|v| v.as_table())
        && let Some(pair) = extract_toml_pair(entry, "base_url", "api_key")
    {
        return Some(pair);
    }

    for (_, item) in model_table.iter() {
        if let Some(entry) = item.as_table()
            && let Some(pair) = extract_toml_pair(entry, "base_url", "api_key")
        {
            return Some(pair);
        }
    }

    None
}

fn read_codex_credentials(path: &Path) -> Option<(String, String)> {
    let raw = fs::read_to_string(path).ok()?;
    let doc: toml_edit::DocumentMut = raw.parse().ok()?;
    let providers = doc.get("model_providers")?.as_table()?;

    let selected = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(name) = selected
        && let Some(entry) = providers.get(name).and_then(|v| v.as_table())
        && let Some(pair) = extract_toml_pair(entry, "base_url", "experimental_bearer_token")
    {
        return Some(pair);
    }

    if let Some(entry) = providers.get("OpenAI").and_then(|v| v.as_table())
        && let Some(pair) = extract_toml_pair(entry, "base_url", "experimental_bearer_token")
    {
        return Some(pair);
    }

    for (_, item) in providers.iter() {
        if let Some(entry) = item.as_table()
            && let Some(pair) = extract_toml_pair(entry, "base_url", "experimental_bearer_token")
        {
            return Some(pair);
        }
    }

    None
}

fn extract_toml_pair(
    table: &toml_edit::Table,
    url_key: &str,
    secret_key: &str,
) -> Option<(String, String)> {
    let base_url = table.get(url_key)?.as_str().and_then(valid_url_str)?;
    let api_key = table.get(secret_key)?.as_str().and_then(valid_secret_str)?;
    Some((base_url, api_key))
}

fn read_claude_credentials(path: &Path) -> Option<(String, String)> {
    let raw = fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    let env_obj = doc.get("env")?.as_object()?;
    let base_url = env_obj
        .get("ANTHROPIC_BASE_URL")
        .and_then(Value::as_str)
        .and_then(valid_url_str)?;
    let api_key = env_obj
        .get("ANTHROPIC_AUTH_TOKEN")
        .and_then(Value::as_str)
        .and_then(valid_secret_str)
        .or_else(|| {
            env_obj
                .get("ANTHROPIC_API_KEY")
                .and_then(Value::as_str)
                .and_then(valid_secret_str)
        })?;
    Some((base_url, api_key))
}

fn read_agy_credentials(path: &Path) -> Option<(String, String)> {
    let raw = fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    let gateway = doc.get("gateway")?.as_object()?;
    let base_url = gateway
        .get("url")
        .and_then(Value::as_str)
        .and_then(valid_url_str)?;
    let api_key = gateway
        .get("apiKey")
        .and_then(Value::as_str)
        .and_then(valid_secret_str)?;
    Some((base_url, api_key))
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
        Some(&s[..s.len() - suffix.len()])
    } else {
        None
    }
}

fn simple_percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn env_with_home(home: &Path) -> MapEnv {
        let mut map = BTreeMap::new();
        map.insert("TM_MEDIA_HOME".to_string(), home.to_string_lossy().to_string());
        MapEnv(map)
    }

    #[test]
    fn resolves_grok_default_and_strips_v1() {
        let tmp = TempDir::new().unwrap();
        let grok = tmp.path().join(".grok");
        fs::create_dir_all(&grok).unwrap();
        fs::write(
            grok.join("config.toml"),
            r#"
[models]
default = "grok-4.7"

[model."other"]
base_url = "https://other.example/v1"
api_key = "sk-other-key"

[model."grok-4.7"]
base_url = "https://token-matrix.com/v1/"
api_key = "sk-grok-secret-123"
"#,
        )
        .unwrap();

        let creds = resolve_credentials_with_env(&env_with_home(tmp.path()));
        assert_eq!(creds.source, "grok:config.toml");
        assert_eq!(creds.gateway_base_url, "https://token-matrix.com");
        assert_eq!(creds.site_url, "https://www.token-matrix.com");
        assert_eq!(creds.api_key.as_deref(), Some("sk-grok-secret-123"));
        assert!(!format!("{creds:?}").contains("sk-grok-secret-123"));
    }

    #[test]
    fn skips_proxy_managed_and_falls_back_through_all_clis() {
        let tmp = TempDir::new().unwrap();
        let grok = tmp.path().join(".grok");
        let codex = tmp.path().join(".codex");
        let claude = tmp.path().join(".claude");
        let agy = tmp.path().join(".gemini").join("config");
        for d in [&grok, &codex, &claude, &agy] {
            fs::create_dir_all(d).unwrap();
        }

        // Grok is PROXY_MANAGED -> skipped.
        fs::write(
            grok.join("config.toml"),
            r#"
[models]
default = "grok-4.7"
[model."grok-4.7"]
base_url = "https://token-matrix.com/v1"
api_key = "PROXY_MANAGED"
"#,
        )
        .unwrap();

        // Codex is valid.
        fs::write(
            codex.join("config.toml"),
            r#"
model_provider = "Custom"
[model_providers.Custom]
base_url = "http://127.0.0.1:43210/v1"
experimental_bearer_token = "sk-codex-key"
"#,
        )
        .unwrap();

        let creds = resolve_credentials_with_env(&env_with_home(tmp.path()));
        assert_eq!(creds.source, "codex:config.toml");
        assert_eq!(creds.gateway_base_url, "http://127.0.0.1:43210");
        assert_eq!(creds.site_url, "http://127.0.0.1:43210");
        assert_eq!(creds.api_key.as_deref(), Some("sk-codex-key"));

        // Make Codex PROXY_MANAGED -> falls back to Claude (also tests ANTHROPIC_API_KEY fallback when AUTH_TOKEN is PROXY_MANAGED).
        fs::write(
            codex.join("config.toml"),
            r#"
model_provider = "OpenAI"
[model_providers.OpenAI]
base_url = "https://token-matrix.com/v1"
experimental_bearer_token = "PROXY_MANAGED"
"#,
        )
        .unwrap();
        fs::write(
            claude.join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://my-gw.example.org","ANTHROPIC_AUTH_TOKEN":"PROXY_MANAGED","ANTHROPIC_API_KEY":"sk-claude-fallback"}}"#,
        )
        .unwrap();
        let creds = resolve_credentials_with_env(&env_with_home(tmp.path()));
        assert_eq!(creds.source, "claude:settings.json");
        assert_eq!(creds.gateway_base_url, "https://my-gw.example.org");
        assert_eq!(creds.site_url, "https://my-gw.example.org");
        assert_eq!(creds.api_key.as_deref(), Some("sk-claude-fallback"));

        // Make Claude PROXY_MANAGED -> falls back to Antigravity.
        fs::write(
            claude.join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://my-gw.example.org","ANTHROPIC_AUTH_TOKEN":"PROXY_MANAGED"}}"#,
        )
        .unwrap();
        fs::write(
            agy.join("config.json"),
            r#"{"gateway":{"url":"https://agy-gw.example.net/v1","apiKey":"sk-agy-secret"}}"#,
        )
        .unwrap();
        let creds = resolve_credentials_with_env(&env_with_home(tmp.path()));
        assert_eq!(creds.source, "antigravity:config.json");
        assert_eq!(creds.gateway_base_url, "https://agy-gw.example.net");
        assert_eq!(creds.site_url, "https://agy-gw.example.net");
        assert_eq!(creds.api_key.as_deref(), Some("sk-agy-secret"));
    }

    #[test]
    fn respects_cc_switch_custom_config_dirs() {
        let tmp = TempDir::new().unwrap();
        let cc = tmp.path().join(".cc-switch");
        let custom_grok = tmp.path().join("custom-grok");
        let custom_codex = tmp.path().join("custom-codex");
        let custom_claude = tmp.path().join("custom-claude");
        let custom_agy = tmp.path().join("custom-agy");
        for d in [&cc, &custom_grok, &custom_codex, &custom_claude, &custom_agy] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(
            cc.join("settings.json"),
            serde_json::json!({
                "grokConfigDir": "~/custom-grok",
                "codexConfigDir": "~/custom-codex",
                "claudeConfigDir": "~/custom-claude",
                "agyConfigDir": "~/custom-agy",
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            custom_agy.join("config.json"),
            r#"{"gateway":{"url":"https://token-matrix.com","apiKey":"sk-custom-agy"}}"#,
        )
        .unwrap();

        let creds = resolve_credentials_with_env(&env_with_home(tmp.path()));
        assert_eq!(creds.source, "antigravity:config.json");
        assert_eq!(creds.api_key.as_deref(), Some("sk-custom-agy"));
    }

    #[test]
    fn explicit_env_wins_and_fallback_env_works() {
        let tmp = TempDir::new().unwrap();
        let mut env = env_with_home(tmp.path());
        env.0
            .insert("TOKEN_MATRIX_API_KEY".to_string(), "sk-fallback".to_string());
        env.0
            .insert("OPENAI_BASE_URL".to_string(), "https://fb.example.com/v1".to_string());
        let creds = resolve_credentials_with_env(&env);
        assert_eq!(creds.source, "env:TOKEN_MATRIX_API_KEY");
        assert_eq!(creds.gateway_base_url, "https://fb.example.com");
        assert_eq!(creds.site_url, "https://fb.example.com");

        env.0
            .insert("TM_MEDIA_API_KEY".to_string(), "sk-explicit".to_string());
        env.0
            .insert("TM_MEDIA_SITE_URL".to_string(), "https://site.example.com/".to_string());
        let creds = resolve_credentials_with_env(&env);
        assert_eq!(creds.source, "env:TM_MEDIA_API_KEY");
        assert_eq!(creds.api_key.as_deref(), Some("sk-explicit"));
        assert_eq!(creds.site_url, "https://site.example.com");
    }

    #[test]
    fn redact_secret_masks_raw_and_encoded() {
        let secret = "sk-abc+def/12345";
        let raw = format!("Authorization failed for key {secret} and escaped sk-abc+def\\/12345");
        let redacted = redact_secret(&raw, secret);
        assert!(!redacted.contains(secret));
        assert!(!redacted.contains("sk-abc+def\\/12345"));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn same_origin_checks_scheme_host_and_effective_port() {
        assert!(same_origin(
            "https://token-matrix.com",
            "https://token-matrix.com:443/v1/images/1.png"
        ));
        assert!(!same_origin(
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8081/file.png"
        ));
        assert!(!same_origin(
            "https://token-matrix.com",
            "https://cdn.example.org/file.png"
        ));
    }
}
