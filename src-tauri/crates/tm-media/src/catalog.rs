use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::credentials::{ResolvedCredentials, current_home_dir, redact_optional_secret};

pub const CATALOG_TTL: Duration = Duration::from_secs(60);
const DISK_CATALOG_FRESH_SECS: u64 = 300;
const DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1500);

const VIDEO_PREFIXES: &[&str] = &[
    "grok-imagine-video",
    "seedance",
    "veo",
    "wan",
    "sora",
    "kling",
];

const IMAGE_PREFIXES: &[&str] = &[
    "grok-imagine-image",
    "gpt-image",
    "seedream",
    "nano-banana",
    "dall-e",
    "flux",
];

const AUDIO_PREFIXES: &[&str] = &[
    "elevenlabs",
    "minimax-speech",
    "seed-tts",
    "seed-audio",
    "tts-",
    "gpt-4o-mini-tts",
    "cosyvoice",
    "fish-speech",
    "suno",
    "udio",
    "lyria",
    "musicgen",
];

const THREE_D_PREFIXES: &[&str] = &[
    "tripo",
    "meshy",
    "hyper3d",
    "rodin",
    "seed3d",
    "hunyuan3d",
    "trellis",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MediaEndpoints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extend: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl MediaEndpoints {
    pub fn get(&self, key: &str) -> Option<&str> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let named = if trimmed.eq_ignore_ascii_case("generate") {
            self.generate.as_deref()
        } else if trimmed.eq_ignore_ascii_case("edit") {
            self.edit.as_deref()
        } else if trimmed.eq_ignore_ascii_case("status") {
            self.status.as_deref()
        } else if trimmed.eq_ignore_ascii_case("content") {
            self.content.as_deref()
        } else if trimmed.eq_ignore_ascii_case("extend") {
            self.extend.as_deref()
        } else {
            None
        };
        if let Some(ep) = named.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(ep);
        }

        if let Some(ep) = self
            .extra
            .get(trimmed)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(ep);
        }

        self.extra.iter().find_map(|(k, v)| {
            if k.eq_ignore_ascii_case(trimmed) {
                v.as_str().map(str::trim).filter(|s| !s.is_empty())
            } else {
                None
            }
        })
    }

    pub fn insert_extra(&mut self, key: impl Into<String>, endpoint: impl Into<String>) {
        self.extra
            .insert(key.into(), Value::String(endpoint.into()));
    }

    /// Resolve a gateway-relative endpoint for `operation`:
    /// 1. `endpoints[operation]`
    /// 2. Standard operation alias (`text_to_image -> generate`, `video_to_video -> edit`, etc.)
    /// 3. `endpoints["generate"]`
    /// 4. Caller-provided `fallback`
    ///
    /// All resolved endpoints are validated as safe gateway-relative paths (`/` prefix, no `..`, no `://`).
    pub fn resolve_endpoint(
        &self,
        operation: Option<&str>,
        fallback: &str,
    ) -> Result<String, String> {
        let candidate = if let Some(op) = operation.map(str::trim).filter(|s| !s.is_empty()) {
            self.get(op)
                .or_else(|| operation_endpoint_alias(op).and_then(|alias| self.get(alias)))
                .or_else(|| self.get("generate"))
                .unwrap_or(fallback)
        } else {
            self.get("generate").unwrap_or(fallback)
        };
        validate_relative_endpoint(candidate)
    }
}

pub fn operation_endpoint_alias(operation: &str) -> Option<&'static str> {
    match operation.trim().to_ascii_lowercase().as_str() {
        "text_to_image" => Some("generate"),
        "image_to_image" => Some("edit"),
        "image_upscale" => Some("upscale"),
        "image_cutout" => Some("cutout"),
        "text_to_video" => Some("generate"),
        "image_to_video" => Some("generate"),
        "first_last_frame_to_video" => Some("generate"),
        "video_to_video" => Some("edit"),
        "video_extend" => Some("extend"),
        "video_upscale" => Some("upscale"),
        "video_interpolate" => Some("interpolate"),
        "video_translate" => Some("translate"),
        "text_to_speech" => Some("generate"),
        "text_to_audio" => Some("generate"),
        "text_to_3d" => Some("generate"),
        "image_to_3d" => Some("generate"),
        _ => None,
    }
}

/// Security validation for any server-supplied or user-supplied gateway-relative endpoint.
/// Must start with `/` (and not `//`), contain no `://`, no `..` traversal, and no whitespace/control chars.
pub fn validate_relative_endpoint(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Invalid endpoint: must not be empty.".to_string());
    }
    if !trimmed.starts_with('/') || trimmed.starts_with("//") {
        return Err(format!(
            "Invalid endpoint '{trimmed}': must be a gateway-relative path starting with '/'."
        ));
    }
    // 经典执行器和自定义端点均不能绕过账号目录与报价检查。
    let path = trimmed.split(['?', '#']).next().unwrap_or_default();
    if path.contains('%')
        || path.contains("//")
        || path.split('/').any(|part| part == ".")
        || path.to_ascii_lowercase().starts_with("/api/v1/media")
    {
        return Err("Invalid endpoint for classic media.".into());
    }
    if trimmed.contains("://") || trimmed.contains('\\') {
        return Err(format!(
            "Invalid endpoint '{trimmed}': absolute URLs with '://' are not allowed."
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("..") || lower.contains("%2e%2e") {
        return Err(format!(
            "Invalid endpoint '{trimmed}': path traversal ('..') is not allowed."
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "Invalid endpoint '{trimmed}': whitespace and control characters are not allowed."
        ));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaModelItem {
    pub model: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub family: String,
    pub kind: String,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub price_cny: Option<f64>,
    #[serde(default)]
    pub tiers_cny: Option<BTreeMap<String, f64>>,
    #[serde(default)]
    pub min_duration_seconds: Option<u64>,
    #[serde(default)]
    pub max_duration_seconds: Option<u64>,
    #[serde(default)]
    pub default_duration_seconds: Option<u64>,
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default, rename = "x_spec", skip_serializing_if = "Option::is_none")]
    pub x_spec: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<bool>,
    #[serde(default)]
    pub tools: Option<String>,
    #[serde(default)]
    pub wallet_only: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default, rename = "default")]
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_order: Option<u32>,
    #[serde(default, alias = "extra_hint")]
    pub extra_hint: Option<String>,
    #[serde(default)]
    pub endpoints: MediaEndpoints,
}

pub fn reserved_model(id: &str) -> bool {
    id.split(['/', ':', '\\'])
        .any(|part| part.trim().to_ascii_lowercase().starts_with("xj-"))
}

impl MediaModelItem {
    pub fn requires_quote(&self) -> bool {
        reserved_model(&self.model)
            || self.family.eq_ignore_ascii_case("xj")
            || self.kind == "enhance"
            || self.x_spec.is_some()
            || self.endpoints.get("quote").is_some()
            || ["generate", "edit", "extend", "status", "content"]
                .iter()
                .filter_map(|key| self.endpoints.get(key))
                .chain(self.endpoints.extra.values().filter_map(Value::as_str))
                .any(|path| path.trim().to_ascii_lowercase().starts_with("/api/v1/media"))
    }

    pub fn supports_operation(&self, operation: &str) -> bool {
        let target = operation.trim();
        !target.is_empty()
            && self
                .operations
                .iter()
                .any(|op| op.trim().eq_ignore_ascii_case(target))
    }

    pub fn resolve_endpoint(
        &self,
        operation: Option<&str>,
        fallback: &str,
    ) -> Result<String, String> {
        self.endpoints.resolve_endpoint(operation, fallback)
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpCatalogMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, McpToolOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaCatalog {
    #[serde(default = "default_true", alias = "allow_images")]
    pub allow_images: bool,
    #[serde(default = "default_true", alias = "allow_videos")]
    pub allow_videos: bool,
    #[serde(default = "default_true", alias = "allow_audio")]
    pub allow_audio: bool,
    #[serde(
        default = "default_true",
        rename = "allow3d",
        alias = "allow3D",
        alias = "allow_3d"
    )]
    pub allow_3d: bool,
    #[serde(default)]
    pub allow_enhance: bool,
    #[serde(
        default,
        alias = "confirm_threshold_cny",
        skip_serializing_if = "Option::is_none"
    )]
    pub confirm_threshold_cny: Option<f64>,
    #[serde(default, alias = "schema_version")]
    pub schema_version: Option<u32>,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default)]
    pub items: Vec<MediaModelItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpCatalogMetadata>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub pricing_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiskCatalogEnvelope {
    site_url: String,
    gateway_base_url: String,
    saved_at_unix: u64,
    catalog: MediaCatalog,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn disk_cache_path() -> Option<PathBuf> {
    Some(
        current_home_dir()?
            .join(".cache")
            .join("token-matrix")
            .join("tm-media-catalog.json"),
    )
}

// Never retain account-specific items in the shared legacy discovery cache.
fn classics(mut catalog: MediaCatalog) -> MediaCatalog {
    let n = catalog.items.len();
    catalog.items.retain(|m| !m.requires_quote());
    if catalog.items.len() != n {
        catalog.mcp = None;
    }
    catalog.allow_enhance = false;
    catalog
}

fn load_disk_catalog(creds: &ResolvedCredentials) -> Option<(MediaCatalog, bool)> {
    let path = disk_cache_path()?;
    let bytes = fs::read(path).ok()?;
    let env: DiskCatalogEnvelope = serde_json::from_slice(&bytes).ok()?;
    if env.site_url != creds.site_url || env.gateway_base_url != creds.gateway_base_url {
        return None;
    }
    let age = now_unix_secs().saturating_sub(env.saved_at_unix);
    Some((classics(env.catalog), age <= DISK_CATALOG_FRESH_SECS))
}

fn save_disk_catalog(creds: &ResolvedCredentials, catalog: &MediaCatalog) {
    let Some(path) = disk_cache_path() else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let env = DiskCatalogEnvelope {
        site_url: creds.site_url.clone(),
        gateway_base_url: creds.gateway_base_url.clone(),
        saved_at_unix: now_unix_secs(),
        catalog: catalog.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&env) else {
        return;
    };
    let tmp = parent.join(format!(".tm-media-catalog.tmp.{}", std::process::id()));
    if fs::write(&tmp, &bytes).is_ok() {
        let _ = fs::rename(&tmp, &path);
        let _ = fs::remove_file(&tmp);
    }
}

struct CachedEntry {
    cache_key: (String, String),
    fetched_at: Instant,
    catalog: MediaCatalog,
}

pub struct CatalogCache {
    inner: Mutex<Option<CachedEntry>>,
}

impl Default for CatalogCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

impl CatalogCache {
    /// 兼容旧执行器时沿用本次复核价格的同一份目录，不再请求或降级推断。
    pub(crate) fn set_live(&self, creds: &ResolvedCredentials, catalog: MediaCatalog) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some(CachedEntry {
                cache_key: (creds.site_url.clone(), creds.gateway_base_url.clone()),
                fetched_at: Instant::now(),
                catalog,
            });
        }
    }

    pub fn get_or_fetch<'a>(
        &self,
        client_for_url: &dyn Fn(&str) -> &'a Client,
        creds: &ResolvedCredentials,
        refresh: bool,
    ) -> Result<MediaCatalog, String> {
        let key = (creds.site_url.clone(), creds.gateway_base_url.clone());
        if !refresh
            && let Ok(guard) = self.inner.lock()
            && let Some(entry) = guard.as_ref()
            && entry.cache_key == key
            && entry.fetched_at.elapsed() < CATALOG_TTL
        {
            return Ok(entry.catalog.clone());
        }

        let catalog = fetch_catalog(client_for_url, creds)?;
        if catalog.source == "media-pricing" {
            save_disk_catalog(creds, &catalog);
        }
        self.set_live(creds, catalog.clone());
        Ok(catalog)
    }

    /// Fast, non-blocking-friendly catalog lookup for `initialize` and `tools/list`.
    /// Order: in-memory cache (60s) -> fresh disk cache (5m) -> 1.5s live fetch -> stale disk cache -> None.
    pub fn get_for_discovery<'a>(
        &self,
        client_for_url: &dyn Fn(&str) -> &'a Client,
        creds: &ResolvedCredentials,
    ) -> Option<MediaCatalog> {
        let key = (creds.site_url.clone(), creds.gateway_base_url.clone());
        if let Ok(guard) = self.inner.lock()
            && let Some(entry) = guard.as_ref()
            && entry.cache_key == key
            && entry.fetched_at.elapsed() < CATALOG_TTL
        {
            return Some(entry.catalog.clone());
        }

        let disk_hit = load_disk_catalog(creds);
        if let Some((ref cat, true)) = disk_hit {
            if let Ok(mut guard) = self.inner.lock() {
                *guard = Some(CachedEntry {
                    cache_key: key,
                    fetched_at: Instant::now(),
                    catalog: cat.clone(),
                });
            }
            return Some(cat.clone());
        }

        let pricing_url = format!("{}/api/media-pricing", creds.site_url.trim_end_matches('/'));
        if let Ok(catalog) = fetch_pricing_endpoint_with_timeout(
            client_for_url(&pricing_url),
            &pricing_url,
            DISCOVERY_TIMEOUT,
        ) {
            save_disk_catalog(creds, &catalog);
            if let Ok(mut guard) = self.inner.lock() {
                *guard = Some(CachedEntry {
                    cache_key: key,
                    fetched_at: Instant::now(),
                    catalog: catalog.clone(),
                });
            }
            return Some(catalog);
        }

        disk_hit.map(|(cat, _)| cat)
    }
}

fn fetch_catalog<'a>(
    client_for_url: &dyn Fn(&str) -> &'a Client,
    creds: &ResolvedCredentials,
) -> Result<MediaCatalog, String> {
    let pricing_url = format!("{}/api/media-pricing", creds.site_url.trim_end_matches('/'));
    let pricing_err = match fetch_pricing_endpoint(client_for_url(&pricing_url), &pricing_url) {
        Ok(catalog) => return Ok(catalog),
        Err(err) => redact_optional_secret(&err, creds.api_key.as_deref()),
    };

    // Fallback: query gateway /v1/models with Bearer auth.
    let api_key = match creds.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
        Some(k) => k,
        None => {
            return Err(format!(
                "Failed to fetch live media pricing from {pricing_url}: {pricing_err}. \
                 No API key is configured for /v1/models fallback."
            ));
        }
    };

    let models_url = format!(
        "{}/v1/models",
        creds.gateway_base_url.trim_end_matches('/')
    );
    let fallback = fetch_models_fallback(client_for_url(&models_url), &models_url, api_key, &pricing_err)
        .map_err(|e| redact_optional_secret(&e, Some(api_key)))?;
    Ok(fallback)
}

pub(crate) fn fetch_pricing_endpoint(client: &Client, url: &str) -> Result<MediaCatalog, String> {
    fetch_pricing_endpoint_with_timeout(client, url, Duration::from_secs(15))
}

fn fetch_pricing_endpoint_with_timeout(
    client: &Client,
    url: &str,
    timeout: Duration,
) -> Result<MediaCatalog, String> {
    let resp = client
        .get(url)
        .timeout(timeout)
        .send()
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let mut catalog: MediaCatalog = resp
        .json()
        .map_err(|e| format!("invalid media-pricing JSON: {e}"))?;
    catalog.source = "media-pricing".to_string();
    catalog.pricing_note = None;
    Ok(classics(catalog))
}

fn fetch_models_fallback(
    client: &Client,
    url: &str,
    api_key: &str,
    pricing_err: &str,
) -> Result<MediaCatalog, String> {
    let resp = client
        .get(url)
        .bearer_auth(api_key)
        .timeout(Duration::from_secs(15))
        .send()
        .map_err(|e| format!("Live pricing unavailable ({pricing_err}); /v1/models fallback failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "Live pricing unavailable ({pricing_err}); /v1/models fallback returned HTTP {}",
            status.as_u16()
        ));
    }
    let body: Value = resp
        .json()
        .map_err(|e| format!("Live pricing unavailable ({pricing_err}); invalid /v1/models JSON: {e}"))?;

    let mut items = Vec::new();
    let entries = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array());

    if let Some(arr) = entries {
        for entry in arr {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(id) = id else { continue };
            if let Some(item) = synthesize_item_from_model_id(id) {
                items.push(item);
            }
        }
    }

    Ok(MediaCatalog {
        allow_images: true,
        allow_videos: true,
        allow_audio: true,
        allow_3d: true,
        allow_enhance: false,
        confirm_threshold_cny: None,
        schema_version: None,
        api_base_url: None,
        items,
        mcp: None,
        source: "models-fallback".to_string(),
        pricing_note: Some(format!(
            "Live pricing endpoint was unreachable ({pricing_err}); synthesized media models from /v1/models without prices."
        )),
    })
}

pub fn synthesize_item_from_model_id(id: &str) -> Option<MediaModelItem> {
    if reserved_model(id) {
        return None;
    }
    let lower = id.to_ascii_lowercase();
    let family = infer_family(&lower);

    // 1. 3D models
    if THREE_D_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return Some(MediaModelItem {
            model: id.to_string(),
            name: id.to_string(),
            family,
            kind: "3d".to_string(),
            unit: "per_request".to_string(),
            price_cny: None,
            tiers_cny: None,
            min_duration_seconds: None,
            max_duration_seconds: None,
            default_duration_seconds: None,
            spec: None,
            x_spec: None,
            estimated: None,
            tools: None,
            wallet_only: false,
            enabled: true,
            operations: vec!["text_to_3d".to_string(), "image_to_3d".to_string()],
            is_default: false,
            display_order: None,
            extra_hint: None,
            endpoints: MediaEndpoints {
                generate: Some("/v1/3d/generations".to_string()),
                status: Some("/v1/3d/{request_id}".to_string()),
                content: Some("/v1/3d/{request_id}/content".to_string()),
                ..Default::default()
            },
        });
    }

    // 2. Audio / TTS models
    if AUDIO_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        let is_tts = lower.contains("tts")
            || lower.contains("speech")
            || lower.starts_with("elevenlabs")
            || lower.starts_with("cosyvoice");
        let is_music = lower.contains("audio")
            || lower.starts_with("suno")
            || lower.starts_with("udio")
            || lower.starts_with("lyria")
            || lower.starts_with("musicgen")
            || lower.starts_with("elevenlabs");
        let mut operations = Vec::new();
        if is_tts {
            operations.push("text_to_speech".to_string());
        }
        if is_music {
            operations.push("text_to_audio".to_string());
        }
        if operations.is_empty() {
            operations.push("text_to_speech".to_string());
        }
        let gen_ep = if is_tts {
            "/v1/audio/speech"
        } else {
            "/v1/audio/generations"
        };
        return Some(MediaModelItem {
            model: id.to_string(),
            name: id.to_string(),
            family,
            kind: "audio".to_string(),
            unit: if is_tts {
                "per_100_chars".to_string()
            } else {
                "per_request".to_string()
            },
            price_cny: None,
            tiers_cny: None,
            min_duration_seconds: None,
            max_duration_seconds: None,
            default_duration_seconds: None,
            spec: None,
            x_spec: None,
            estimated: None,
            tools: None,
            wallet_only: false,
            enabled: true,
            operations,
            is_default: false,
            display_order: None,
            extra_hint: None,
            endpoints: MediaEndpoints {
                generate: Some(gen_ep.to_string()),
                status: Some("/v1/audio/{request_id}".to_string()),
                content: Some("/v1/audio/{request_id}/content".to_string()),
                ..Default::default()
            },
        });
    }

    // 3. Post-processing / utility models (upscale, cutout, interpolate, translate)
    let has_upscale = lower.contains("upscale");
    let has_cutout = lower.contains("cutout");
    let has_interpolate = lower.contains("interpolate");
    let has_translate = lower.contains("translate");
    let is_video_prefix = VIDEO_PREFIXES.iter().any(|p| lower.starts_with(p));
    let is_image_prefix = IMAGE_PREFIXES.iter().any(|p| lower.starts_with(p));

    if !is_video_prefix
        && !is_image_prefix
        && (has_upscale || has_cutout || has_interpolate || has_translate)
    {
        let is_video_utility = has_interpolate
            || has_translate
            || (has_upscale && lower.contains("video"));
        if is_video_utility {
            let mut operations = Vec::new();
            let mut endpoints = MediaEndpoints {
                generate: Some("/v1/videos/generations".to_string()),
                status: Some("/v1/videos/{request_id}".to_string()),
                content: Some("/v1/videos/{request_id}/content".to_string()),
                ..Default::default()
            };
            if has_upscale {
                operations.push("video_upscale".to_string());
                endpoints.insert_extra("upscale", "/v1/videos/upscale");
            }
            if has_interpolate {
                operations.push("video_interpolate".to_string());
                endpoints.insert_extra("interpolate", "/v1/videos/interpolate");
            }
            if has_translate {
                operations.push("video_translate".to_string());
                endpoints.insert_extra("translate", "/v1/videos/translate");
            }
            return Some(MediaModelItem {
                model: id.to_string(),
                name: id.to_string(),
                family,
                kind: "video".to_string(),
                unit: "per_request".to_string(),
                price_cny: None,
                tiers_cny: None,
                min_duration_seconds: None,
                max_duration_seconds: None,
                default_duration_seconds: None,
                spec: None,
                x_spec: None,
                estimated: None,
                tools: None,
                wallet_only: false,
                enabled: true,
                operations,
                is_default: false,
                display_order: None,
                extra_hint: None,
                endpoints,
            });
        } else {
            let mut operations = Vec::new();
            let mut endpoints = MediaEndpoints {
                generate: Some("/v1/images/generations".to_string()),
                edit: Some("/v1/images/edits".to_string()),
                ..Default::default()
            };
            if has_upscale {
                operations.push("image_upscale".to_string());
                endpoints.insert_extra("upscale", "/v1/images/upscale");
            }
            if has_cutout {
                operations.push("image_cutout".to_string());
                endpoints.insert_extra("cutout", "/v1/images/cutout");
            }
            return Some(MediaModelItem {
                model: id.to_string(),
                name: id.to_string(),
                family,
                kind: "image".to_string(),
                unit: "per_image".to_string(),
                price_cny: None,
                tiers_cny: None,
                min_duration_seconds: None,
                max_duration_seconds: None,
                default_duration_seconds: None,
                spec: None,
                x_spec: None,
                estimated: None,
                tools: None,
                wallet_only: false,
                enabled: true,
                operations,
                is_default: false,
                display_order: None,
                extra_hint: None,
                endpoints,
            });
        }
    }

    // 4. Standard video & image prefixes
    if !is_video_prefix && !is_image_prefix {
        return None;
    }

    if is_video_prefix {
        let mut endpoints = MediaEndpoints {
            generate: Some("/v1/videos/generations".to_string()),
            edit: Some("/v1/videos/edits".to_string()),
            status: Some("/v1/videos/{request_id}".to_string()),
            content: Some("/v1/videos/{request_id}/content".to_string()),
            extend: Some("/v1/videos/extensions".to_string()),
            ..Default::default()
        };
        let mut operations = vec![
            "text_to_video".to_string(),
            "image_to_video".to_string(),
            "first_last_frame_to_video".to_string(),
            "video_to_video".to_string(),
            "video_extend".to_string(),
        ];
        if has_upscale {
            operations.push("video_upscale".to_string());
            endpoints.insert_extra("upscale", "/v1/videos/upscale");
        }
        if has_interpolate {
            operations.push("video_interpolate".to_string());
            endpoints.insert_extra("interpolate", "/v1/videos/interpolate");
        }
        if has_translate {
            operations.push("video_translate".to_string());
            endpoints.insert_extra("translate", "/v1/videos/translate");
        }
        Some(MediaModelItem {
            model: id.to_string(),
            name: id.to_string(),
            family,
            kind: "video".to_string(),
            unit: "per_second".to_string(),
            price_cny: None,
            tiers_cny: None,
            min_duration_seconds: Some(1),
            max_duration_seconds: Some(15),
            default_duration_seconds: Some(8),
            spec: None,
            x_spec: None,
            estimated: None,
            tools: None,
            wallet_only: false,
            enabled: true,
            operations,
            is_default: false,
            display_order: None,
            extra_hint: None,
            endpoints,
        })
    } else {
        let mut endpoints = MediaEndpoints {
            generate: Some("/v1/images/generations".to_string()),
            edit: Some("/v1/images/edits".to_string()),
            ..Default::default()
        };
        let mut operations = vec!["text_to_image".to_string(), "image_to_image".to_string()];
        if has_upscale {
            operations.push("image_upscale".to_string());
            endpoints.insert_extra("upscale", "/v1/images/upscale");
        }
        if has_cutout {
            operations.push("image_cutout".to_string());
            endpoints.insert_extra("cutout", "/v1/images/cutout");
        }
        Some(MediaModelItem {
            model: id.to_string(),
            name: id.to_string(),
            family,
            kind: "image".to_string(),
            unit: "per_image".to_string(),
            price_cny: None,
            tiers_cny: None,
            min_duration_seconds: None,
            max_duration_seconds: None,
            default_duration_seconds: None,
            spec: None,
            x_spec: None,
            estimated: None,
            tools: None,
            wallet_only: false,
            enabled: true,
            operations,
            is_default: false,
            display_order: None,
            extra_hint: None,
            endpoints,
        })
    }
}

fn infer_family(lower_id: &str) -> String {
    if lower_id.starts_with("grok") {
        "grok".to_string()
    } else if lower_id.starts_with("gpt-")
        || lower_id.starts_with("dall-e")
        || lower_id.starts_with("sora")
        || lower_id.starts_with("tts-")
    {
        "openai".to_string()
    } else if lower_id.starts_with("seedream")
        || lower_id.starts_with("seedance")
        || lower_id.starts_with("seed-tts")
        || lower_id.starts_with("seed-audio")
        || lower_id.starts_with("seed3d")
    {
        "seed".to_string()
    } else if lower_id.starts_with("nano-banana")
        || lower_id.starts_with("veo")
        || lower_id.starts_with("lyria")
    {
        "google".to_string()
    } else if lower_id.starts_with("wan") {
        "wan".to_string()
    } else if lower_id.starts_with("kling") {
        "kling".to_string()
    } else if lower_id.starts_with("elevenlabs") {
        "elevenlabs".to_string()
    } else if lower_id.starts_with("minimax") {
        "minimax".to_string()
    } else if lower_id.starts_with("tripo") {
        "tripo".to_string()
    } else if lower_id.starts_with("meshy") {
        "meshy".to_string()
    } else if lower_id.starts_with("hyper3d") || lower_id.starts_with("rodin") {
        "hyper3d".to_string()
    } else {
        lower_id
            .split('-')
            .next()
            .unwrap_or("unknown")
            .to_string()
    }
}

pub fn inferred_kind_for_operation(operation: &str) -> Option<&'static str> {
    let op = operation.trim().to_ascii_lowercase();
    if op.is_empty() {
        return None;
    }
    if op.ends_with("_to_image") || op.starts_with("image_") && !op.ends_with("_to_video") && !op.ends_with("_to_3d") {
        return Some("image");
    }
    if op.ends_with("_to_video") || op.starts_with("video_") {
        return Some("video");
    }
    if op.ends_with("_to_speech") || op.ends_with("_to_audio") || op.starts_with("audio_") {
        return Some("audio");
    }
    if op.ends_with("_to_3d") || op.starts_with("3d_") {
        return Some("3d");
    }
    None
}

pub fn model_matches_operation_filter(model: &MediaModelItem, operation: &str) -> bool {
    let op = operation.trim();
    if op.is_empty() {
        return true;
    }
    if !model.operations.is_empty() {
        return model.supports_operation(op);
    }
    // Legacy catalogs without `operations` fall back to matching by inferred kind.
    inferred_kind_for_operation(op).is_none_or(|k| model.kind.eq_ignore_ascii_case(k))
}

/// Generic model selector driven entirely by the live server catalog (no hardcoded family preference):
/// 1. Filter to `enabled == true` and matching `kind` (when specified).
/// 2. If `requested` is provided: match exact model ID -> family -> prefix (preferring models that
///    support `required_operation` and/or are marked `default == true` for family/prefix matches).
/// 3. If `requested` is omitted: prefer candidates explicitly declaring `required_operation`, then
///    compatible candidates (including legacy `operations.is_empty()`), then all candidates;
///    within the chosen pool, prefer the first server-marked `default == true`, else the first item
///    in server order.
pub fn select_model<'a>(
    catalog: &'a MediaCatalog,
    kind: Option<&str>,
    requested: Option<&str>,
    required_operation: Option<&str>,
) -> Result<&'a MediaModelItem, String> {
    let kind_clean = kind.map(str::trim).filter(|s| !s.is_empty());
    let candidates: Vec<&MediaModelItem> = catalog
        .items
        .iter()
        .filter(|item| {
            item.enabled
                && !item.requires_quote()
                && kind_clean.is_none_or(|k| item.kind.eq_ignore_ascii_case(k))
        })
        .collect();
    let kind_label = kind_clean.unwrap_or("media");
    if candidates.is_empty() {
        return Err(format!(
            "No enabled {kind_label} models are currently available."
        ));
    }

    let req_op = required_operation.map(str::trim).filter(|s| !s.is_empty());

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return match_requested_model(&candidates, req, kind_label, req_op);
    }

    let pool: Vec<&MediaModelItem> = if let Some(op) = req_op {
        let explicit: Vec<&MediaModelItem> = candidates
            .iter()
            .copied()
            .filter(|m| m.supports_operation(op))
            .collect();
        if !explicit.is_empty() {
            explicit
        } else {
            let compatible: Vec<&MediaModelItem> = candidates
                .iter()
                .copied()
                .filter(|m| m.operations.is_empty())
                .collect();
            if !compatible.is_empty() {
                compatible
            } else {
                candidates
            }
        }
    } else {
        candidates
    };

    if let Some(default_model) = pool.iter().copied().find(|m| m.is_default) {
        return Ok(default_model);
    }

    Ok(pool[0])
}

#[allow(dead_code)]
pub fn select_image_model<'a>(
    catalog: &'a MediaCatalog,
    requested: Option<&str>,
) -> Result<&'a MediaModelItem, String> {
    select_model(catalog, Some("image"), requested, None)
}

#[allow(dead_code)]
pub fn select_video_model<'a>(
    catalog: &'a MediaCatalog,
    requested: Option<&str>,
) -> Result<&'a MediaModelItem, String> {
    select_model(catalog, Some("video"), requested, None)
}

fn match_requested_model<'a>(
    candidates: &[&'a MediaModelItem],
    req: &str,
    kind: &str,
    required_operation: Option<&str>,
) -> Result<&'a MediaModelItem, String> {
    if let Some(exact) = candidates
        .iter()
        .copied()
        .find(|m| m.model.eq_ignore_ascii_case(req))
    {
        return Ok(exact);
    }

    let pick_preferred = |matches: Vec<&'a MediaModelItem>| -> Option<&'a MediaModelItem> {
        if matches.is_empty() {
            return None;
        }
        if let Some(op) = required_operation {
            let op_matches: Vec<&MediaModelItem> = matches
                .iter()
                .copied()
                .filter(|m| m.supports_operation(op))
                .collect();
            if !op_matches.is_empty() {
                return op_matches
                    .iter()
                    .copied()
                    .find(|m| m.is_default)
                    .or_else(|| op_matches.first().copied());
            }
            let compat_matches: Vec<&MediaModelItem> = matches
                .iter()
                .copied()
                .filter(|m| m.operations.is_empty())
                .collect();
            if !compat_matches.is_empty() {
                return compat_matches
                    .iter()
                    .copied()
                    .find(|m| m.is_default)
                    .or_else(|| compat_matches.first().copied());
            }
        }
        matches
            .iter()
            .copied()
            .find(|m| m.is_default)
            .or_else(|| matches.first().copied())
    };

    let by_family: Vec<&MediaModelItem> = candidates
        .iter()
        .copied()
        .filter(|m| m.family.eq_ignore_ascii_case(req))
        .collect();
    if let Some(m) = pick_preferred(by_family) {
        return Ok(m);
    }

    let req_lower = req.to_ascii_lowercase();
    let by_prefix: Vec<&MediaModelItem> = candidates
        .iter()
        .copied()
        .filter(|m| m.model.to_ascii_lowercase().starts_with(&req_lower))
        .collect();
    if let Some(m) = pick_preferred(by_prefix) {
        return Ok(m);
    }

    let available: Vec<&str> = candidates.iter().map(|m| m.model.as_str()).collect();
    Err(format!(
        "Requested {kind} model '{req}' is not enabled or unavailable. Available {kind} models: {}",
        available.join(", ")
    ))
}

fn lookup_tier_ci(tiers: &BTreeMap<String, f64>, key: &str) -> Option<f64> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    tiers.get(trimmed).copied().or_else(|| {
        tiers
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(trimmed))
            .map(|(_, &v)| v)
    })
}

pub fn normalize_size_to_k_tier(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    let (w_str, h_str) = trimmed
        .split_once('x')
        .or_else(|| trimmed.split_once('X'))
        .or_else(|| trimmed.split_once('×'))?;
    let w = w_str.trim().parse::<u64>().ok()?;
    let h = h_str.trim().parse::<u64>().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let max_dim = w.max(h);
    if max_dim <= 1536 {
        Some("1K")
    } else if max_dim <= 3072 {
        Some("2K")
    } else if max_dim <= 6144 {
        Some("4K")
    } else {
        Some("8K")
    }
}

pub fn estimate_image_cny(
    model: &MediaModelItem,
    resolution_or_size: Option<&str>,
    count: u64,
) -> Option<f64> {
    let n = count.max(1) as f64;
    let unit_price = if let Some(spec) = resolution_or_size
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        model
            .tiers_cny
            .as_ref()
            .and_then(|tiers| {
                lookup_tier_ci(tiers, spec).or_else(|| {
                    normalize_size_to_k_tier(spec).and_then(|k| lookup_tier_ci(tiers, k))
                })
            })
            .or(model.price_cny)
    } else {
        model.price_cny.or_else(|| {
            model.tiers_cny.as_ref().and_then(|tiers| {
                lookup_tier_ci(tiers, "1K")
                    .or_else(|| lookup_tier_ci(tiers, "default"))
                    .or_else(|| tiers.values().next().copied())
            })
        })
    };
    unit_price.map(|p| round_cny(p * n))
}

pub fn estimate_video_cny(
    model: &MediaModelItem,
    resolution: &str,
    duration_seconds: u64,
) -> Option<f64> {
    let rate = model
        .tiers_cny
        .as_ref()
        .and_then(|tiers| {
            lookup_tier_ci(tiers, resolution).or_else(|| {
                normalize_size_to_k_tier(resolution).and_then(|k| lookup_tier_ci(tiers, k))
            })
        })
        .or(model.price_cny)?;

    let unit_lower = model.unit.trim().to_ascii_lowercase();
    if matches!(unit_lower.as_str(), "per_request" | "per_video" | "per_task") {
        Some(round_cny(rate))
    } else {
        Some(round_cny(rate * duration_seconds as f64))
    }
}

#[allow(dead_code)]
pub fn estimate_audio_cny(
    model: &MediaModelItem,
    text_char_count: usize,
    tier: Option<&str>,
) -> Option<f64> {
    estimate_audio_cny_with_duration(model, text_char_count, tier, None)
}

pub fn estimate_audio_cny_with_duration(
    model: &MediaModelItem,
    text_char_count: usize,
    tier: Option<&str>,
    duration_seconds: Option<u64>,
) -> Option<f64> {
    let rate = tier
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|t| {
            model
                .tiers_cny
                .as_ref()
                .and_then(|tiers| lookup_tier_ci(tiers, t))
        })
        .or(model.price_cny)
        .or_else(|| {
            model.tiers_cny.as_ref().and_then(|tiers| {
                lookup_tier_ci(tiers, "default").or_else(|| tiers.values().next().copied())
            })
        })?;

    match model.unit.trim().to_ascii_lowercase().as_str() {
        "per_100_chars" | "per_100_characters" => {
            let blocks = text_char_count.max(1).div_ceil(100) as f64;
            Some(round_cny(rate * blocks))
        }
        "per_1k_chars" | "per_1000_chars" => {
            let blocks = text_char_count.max(1).div_ceil(1000) as f64;
            Some(round_cny(rate * blocks))
        }
        "per_second" => {
            let secs = duration_seconds
                .or(model.default_duration_seconds)
                .unwrap_or(1) as f64;
            Some(round_cny(rate * secs))
        }
        _ => Some(round_cny(rate)),
    }
}

pub fn estimate_3d_cny(model: &MediaModelItem, tier: Option<&str>) -> Option<f64> {
    let price = if let Some(t) = tier.map(str::trim).filter(|s| !s.is_empty()) {
        model
            .tiers_cny
            .as_ref()
            .and_then(|tiers| lookup_tier_ci(tiers, t))
            .or(model.price_cny)
    } else {
        model.price_cny.or_else(|| {
            model.tiers_cny.as_ref().and_then(|tiers| {
                lookup_tier_ci(tiers, "standard")
                    .or_else(|| lookup_tier_ci(tiers, "default"))
                    .or_else(|| tiers.values().next().copied())
            })
        })
    };
    price.map(round_cny)
}

pub fn choose_video_resolution(model: &MediaModelItem, requested: Option<&str>) -> String {
    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(tiers) = model.tiers_cny.as_ref()
            && let Some((canonical, _)) = tiers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(req))
        {
            return canonical.clone();
        }
        return req.to_string();
    }
    if let Some(tiers) = model.tiers_cny.as_ref() {
        for preferred in ["720p", "768p", "1080p", "480p", "360p", "2K", "4K"] {
            if let Some((canonical, _)) = tiers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(preferred))
            {
                return canonical.clone();
            }
        }
        if let Some(first_key) = tiers.keys().next() {
            return first_key.clone();
        }
    }
    "720p".to_string()
}

pub fn choose_video_duration(model: &MediaModelItem, requested: Option<u64>) -> Result<u64, String> {
    let default_dur = model.default_duration_seconds.unwrap_or(8);
    let dur = requested.unwrap_or(default_dur);
    if let Some(min) = model.min_duration_seconds
        && dur < min
    {
        return Err(format!(
            "Invalid duration {dur}s for model '{}': minimum is {min}s.",
            model.model
        ));
    }
    if let Some(max) = model.max_duration_seconds
        && dur > max
    {
        return Err(format!(
            "Invalid duration {dur}s for model '{}': maximum is {max}s.",
            model.model
        ));
    }
    Ok(dur)
}

fn round_cny(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classic_sources_cannot_restore_private_items_or_routes() {
        let old: MediaCatalog = serde_json::from_value(json!({
            "allowEnhance":true, "mcp":{"instructions":"xj-private"},
            "items":[
                {"model":"classic","kind":"image"},
                {"model":"models/XJ-image","kind":"image"},
                {"model":"foo:xj-speech","kind":"audio"},
                {"model":"other","kind":"image","family":"xj"},
                {"model":"alternate","kind":"video","endpoints":{"status":"/api/v1/media/videos/{id}"}}
            ]
        })).unwrap();
        let clean = classics(old);
        assert_eq!(clean.items.len(), 1);
        assert_eq!(clean.items[0].model, "classic");
        assert!(!clean.allow_enhance && clean.mcp.is_none());
        for id in ["xj-seedance", "models/XJ-gpt-image", "vendor:xj-tripo"] {
            assert!(synthesize_item_from_model_id(id).is_none());
        }
        for path in ["/api/v1/media/models", "/./api/v1/media/images", "/api/%76%31/media/tasks"] {
            assert!(validate_relative_endpoint(path).is_err());
        }
    }

    fn sample_v2_catalog() -> MediaCatalog {
        serde_json::from_value(json!({
            "schemaVersion": 2,
            "allowImages": true,
            "allowVideos": true,
            "allowAudio": true,
            "allow3d": true,
            "items": [
                {
                    "model": "seedream-4.0",
                    "name": "Seedream 4.0",
                    "family": "seed",
                    "kind": "image",
                    "unit": "per_image",
                    "tiersCny": { "1K": 0.04, "2K": 0.08, "4K": 0.16 },
                    "operations": ["text_to_image", "image_to_image"],
                    "default": false,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/images/generations",
                        "edit": "/v1/images/edits"
                    }
                },
                {
                    "model": "gpt-image-2.6-sunburst",
                    "name": "GPT Image 2.6",
                    "family": "openai",
                    "kind": "image",
                    "unit": "per_image",
                    "priceCny": 0.05,
                    "tiersCny": { "1K": 0.05, "2K": 0.10, "4K": 0.20 },
                    "operations": ["text_to_image", "image_to_image", "image_upscale"],
                    "default": true,
                    "extraHint": "Supports 1K/2K/4K and upscale",
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/images/generations",
                        "edit": "/v1/images/edits",
                        "upscale": "/v1/images/upscale"
                    }
                },
                {
                    "model": "grok-imagine-image-2.0",
                    "name": "Grok Imagine 2.0",
                    "family": "grok",
                    "kind": "image",
                    "unit": "per_image",
                    "priceCny": 0.03,
                    "operations": ["text_to_image"],
                    "default": false,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/images/generations"
                    }
                },
                {
                    "model": "seedance-2.0",
                    "name": "Seedance 2.0",
                    "family": "seed",
                    "kind": "video",
                    "unit": "per_second",
                    "tiersCny": { "480p": 0.15, "720p": 0.25, "1080p": 0.4, "2K": 0.6 },
                    "minDurationSeconds": 2,
                    "maxDurationSeconds": 12,
                    "defaultDurationSeconds": 5,
                    "operations": ["text_to_video", "image_to_video", "first_last_frame_to_video"],
                    "default": true,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/videos/generations",
                        "status": "/v1/videos/{request_id}",
                        "content": "/v1/videos/{request_id}/content"
                    }
                },
                {
                    "model": "grok-imagine-video-1.5",
                    "name": "Grok Video 1.5",
                    "family": "grok",
                    "kind": "video",
                    "unit": "per_second",
                    "tiersCny": { "480p": 0.2, "720p": 0.24, "1080p": 0.3 },
                    "minDurationSeconds": 1,
                    "maxDurationSeconds": 15,
                    "defaultDurationSeconds": 8,
                    "operations": ["text_to_video", "image_to_video", "video_to_video", "video_extend"],
                    "default": false,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/videos/generations",
                        "edit": "/v1/videos/edits",
                        "extend": "/v1/videos/extensions",
                        "status": "/v1/videos/{request_id}",
                        "content": "/v1/videos/{request_id}/content"
                    }
                },
                {
                    "model": "topaz-video-enhancer",
                    "name": "Topaz Video Enhancer",
                    "family": "topaz",
                    "kind": "video",
                    "unit": "per_request",
                    "tiersCny": { "1080p": 1.2, "4K": 2.5 },
                    "operations": ["video_upscale", "video_interpolate"],
                    "enabled": true,
                    "endpoints": {
                        "upscale": "/v1/videos/upscale",
                        "interpolate": "/v1/videos/interpolate",
                        "status": "/v1/videos/{request_id}"
                    }
                },
                {
                    "model": "elevenlabs-multilingual-v2",
                    "name": "ElevenLabs v2",
                    "family": "elevenlabs",
                    "kind": "audio",
                    "unit": "per_100_chars",
                    "priceCny": 0.02,
                    "operations": ["text_to_speech"],
                    "default": true,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/audio/speech"
                    }
                },
                {
                    "model": "tripo-v2.5",
                    "name": "Tripo 2.5",
                    "family": "tripo",
                    "kind": "3d",
                    "unit": "per_request",
                    "tiersCny": { "standard": 1.5, "pbr": 2.8 },
                    "operations": ["text_to_3d", "image_to_3d"],
                    "default": true,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/3d/generations",
                        "status": "/v1/3d/{request_id}",
                        "content": "/v1/3d/{request_id}/content"
                    }
                }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn deserializes_legacy_v1_catalog_with_safe_defaults() {
        let legacy: MediaCatalog = serde_json::from_value(json!({
            "allowImages": true,
            "allowVideos": false,
            "items": [{
                "model": "legacy-img",
                "kind": "image",
                "priceCny": 0.03,
                "enabled": true,
                "endpoints": { "generate": "/v1/images/generations" }
            }]
        }))
        .unwrap();

        assert!(legacy.allow_images);
        assert!(!legacy.allow_videos);
        assert!(legacy.allow_audio);
        assert!(legacy.allow_3d);
        assert_eq!(legacy.schema_version, None);
        assert_eq!(legacy.items.len(), 1);
        assert!(legacy.items[0].operations.is_empty());
        assert!(!legacy.items[0].is_default);
        assert_eq!(legacy.items[0].extra_hint, None);
    }

    #[test]
    fn select_model_respects_server_default_order_and_operation_not_hardcoded_grok() {
        let cat = sample_v2_catalog();

        // Default image model is server-marked default (gpt-image-2.6-sunburst), NOT grok!
        let img = select_model(&cat, Some("image"), None, Some("text_to_image")).unwrap();
        assert_eq!(img.model, "gpt-image-2.6-sunburst");

        // When no model has default=true, server order wins (not grok).
        let mut no_default = cat.clone();
        for item in &mut no_default.items {
            item.is_default = false;
        }
        let first_img = select_model(&no_default, Some("image"), None, Some("text_to_image")).unwrap();
        assert_eq!(first_img.model, "seedream-4.0");

        // Operation filtering selects the video model supporting video_to_video even though seedance is default.
        let v2v = select_model(&cat, Some("video"), None, Some("video_to_video")).unwrap();
        assert_eq!(v2v.model, "grok-imagine-video-1.5");

        let upscale = select_model(&cat, Some("video"), None, Some("video_upscale")).unwrap();
        assert_eq!(upscale.model, "topaz-video-enhancer");

        let audio = select_model(&cat, Some("audio"), None, Some("text_to_speech")).unwrap();
        assert_eq!(audio.model, "elevenlabs-multilingual-v2");

        let model3d = select_model(&cat, Some("3d"), None, Some("image_to_3d")).unwrap();
        assert_eq!(model3d.model, "tripo-v2.5");
    }

    #[test]
    fn resolve_endpoint_supports_direct_alias_fallback_and_blocks_unsafe_paths() {
        let mut eps = MediaEndpoints {
            generate: Some("/v1/videos/generations".to_string()),
            edit: Some("/v1/videos/edits".to_string()),
            extend: Some("/v1/videos/extensions".to_string()),
            ..Default::default()
        };
        eps.insert_extra("upscale", "/v1/videos/upscale");
        eps.insert_extra("video_translate", "/v1/videos/custom-translate");

        assert_eq!(
            eps.resolve_endpoint(Some("text_to_video"), "/fallback").unwrap(),
            "/v1/videos/generations"
        );
        assert_eq!(
            eps.resolve_endpoint(Some("video_to_video"), "/fallback").unwrap(),
            "/v1/videos/edits"
        );
        assert_eq!(
            eps.resolve_endpoint(Some("video_extend"), "/fallback").unwrap(),
            "/v1/videos/extensions"
        );
        assert_eq!(
            eps.resolve_endpoint(Some("video_upscale"), "/fallback").unwrap(),
            "/v1/videos/upscale"
        );
        assert_eq!(
            eps.resolve_endpoint(Some("video_translate"), "/fallback").unwrap(),
            "/v1/videos/custom-translate"
        );
        // Unmapped operation falls back to generate
        assert_eq!(
            eps.resolve_endpoint(Some("video_interpolate"), "/v1/videos/interpolate").unwrap(),
            "/v1/videos/generations"
        );

        // Security validation rejects unsafe endpoints
        assert!(validate_relative_endpoint("https://evil.test/v1").is_err());
        assert!(validate_relative_endpoint("http://127.0.0.1/v1").is_err());
        assert!(validate_relative_endpoint("//evil.test/v1").is_err());
        assert!(validate_relative_endpoint("/v1/../admin").is_err());
        assert!(validate_relative_endpoint("/v1/%2e%2e/admin").is_err());
        assert!(validate_relative_endpoint("v1/images/generations").is_err());
        assert!(validate_relative_endpoint("/v1/foo\r\nbar").is_err());
        assert!(validate_relative_endpoint("/v1/videos/{request_id}").is_ok());

        let mut evil = MediaEndpoints::default();
        evil.insert_extra("upscale", "https://evil.test/steal");
        assert!(evil.resolve_endpoint(Some("image_upscale"), "/v1/images/upscale").is_err());
    }

    #[test]
    fn multimodal_cost_estimators_handle_tiers_dimensions_and_units() {
        let cat = sample_v2_catalog();
        let img = select_model(&cat, Some("image"), Some("gpt-image-2.6-sunburst"), None).unwrap();
        assert_eq!(estimate_image_cny(img, Some("2K"), 1), Some(0.10));
        assert_eq!(estimate_image_cny(img, Some("2048x2048"), 2), Some(0.20));
        assert_eq!(estimate_image_cny(img, Some("1024x1024"), 3), Some(0.15));
        assert_eq!(estimate_image_cny(img, Some("4096x4096"), 2), Some(0.40));
        assert_eq!(estimate_image_cny(img, None, 2), Some(0.10));

        let vid_sec = select_model(&cat, Some("video"), Some("seedance-2.0"), None).unwrap();
        assert_eq!(estimate_video_cny(vid_sec, "2K", 5), Some(3.0));

        let vid_req = select_model(&cat, Some("video"), Some("topaz-video-enhancer"), None).unwrap();
        assert_eq!(estimate_video_cny(vid_req, "4K", 10), Some(2.5));

        let audio = select_model(&cat, Some("audio"), None, None).unwrap();
        assert_eq!(estimate_audio_cny(audio, 50, None), Some(0.02));
        assert_eq!(estimate_audio_cny(audio, 100, None), Some(0.02));
        assert_eq!(estimate_audio_cny(audio, 101, None), Some(0.04));
        assert_eq!(estimate_audio_cny(audio, 250, None), Some(0.06));

        let mut audio_sec = audio.clone();
        audio_sec.unit = "per_second".to_string();
        audio_sec.price_cny = Some(0.05);
        audio_sec.default_duration_seconds = Some(10);
        assert_eq!(estimate_audio_cny(&audio_sec, 100, None), Some(0.5));

        let m3d = select_model(&cat, Some("3d"), None, None).unwrap();
        assert_eq!(estimate_3d_cny(m3d, Some("pbr")), Some(2.8));
        assert_eq!(estimate_3d_cny(m3d, None), Some(1.5));
    }

    #[test]
    fn models_fallback_synthesizes_audio_3d_and_utility_models() {
        for (id, expected_kind, expected_op) in [
            ("elevenlabs-v2", "audio", "text_to_speech"),
            ("minimax-speech-02", "audio", "text_to_speech"),
            ("seed-tts-2.0", "audio", "text_to_speech"),
            ("seed-audio-1.0", "audio", "text_to_audio"),
            ("tripo-2.5", "3d", "text_to_3d"),
            ("meshy-4", "3d", "image_to_3d"),
            ("hyper3d-gen2", "3d", "text_to_3d"),
            ("rodin-v2", "3d", "image_to_3d"),
            ("seed3d-1.0", "3d", "text_to_3d"),
            ("esrgan-upscale-4x", "image", "image_upscale"),
            ("bria-cutout-v2", "image", "image_cutout"),
            ("rife-video-interpolate", "video", "video_interpolate"),
            ("heygem-video-translate", "video", "video_translate"),
            ("topaz-video-upscale", "video", "video_upscale"),
        ] {
            let item = synthesize_item_from_model_id(id)
                .unwrap_or_else(|| panic!("expected model '{id}' to be synthesized"));
            assert_eq!(item.kind, expected_kind, "wrong kind for {id}");
            assert!(
                item.supports_operation(expected_op),
                "expected {id} to support {expected_op}, got {:?}",
                item.operations
            );
        }
        assert!(synthesize_item_from_model_id("gpt-5").is_none());
    }
}
