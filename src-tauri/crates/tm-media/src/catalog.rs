use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::credentials::{ResolvedCredentials, redact_optional_secret};

pub const CATALOG_TTL: Duration = Duration::from_secs(60);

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaEndpoints {
    pub generate: Option<String>,
    pub edit: Option<String>,
    pub status: Option<String>,
    pub content: Option<String>,
    pub extend: Option<String>,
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
    #[serde(default)]
    pub tools: Option<String>,
    #[serde(default)]
    pub wallet_only: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub endpoints: MediaEndpoints,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaCatalog {
    #[serde(default = "default_true")]
    pub allow_images: bool,
    #[serde(default = "default_true")]
    pub allow_videos: bool,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default)]
    pub items: Vec<MediaModelItem>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub pricing_note: Option<String>,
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
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some(CachedEntry {
                cache_key: key,
                fetched_at: Instant::now(),
                catalog: catalog.clone(),
            });
        }
        Ok(catalog)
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

fn fetch_pricing_endpoint(client: &Client, url: &str) -> Result<MediaCatalog, String> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(15))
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
    Ok(catalog)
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
        api_base_url: None,
        items,
        source: "models-fallback".to_string(),
        pricing_note: Some(format!(
            "Live pricing endpoint was unreachable ({pricing_err}); synthesized media models from /v1/models without prices."
        )),
    })
}

fn synthesize_item_from_model_id(id: &str) -> Option<MediaModelItem> {
    let lower = id.to_ascii_lowercase();
    let is_video = VIDEO_PREFIXES.iter().any(|p| lower.starts_with(p));
    let is_image = IMAGE_PREFIXES.iter().any(|p| lower.starts_with(p));
    if !is_video && !is_image {
        return None;
    }

    let family = infer_family(&lower);
    if is_video {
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
            tools: None,
            wallet_only: false,
            enabled: true,
            endpoints: MediaEndpoints {
                generate: Some("/v1/videos/generations".to_string()),
                edit: Some("/v1/videos/edits".to_string()),
                status: Some("/v1/videos/{request_id}".to_string()),
                content: Some("/v1/videos/{request_id}/content".to_string()),
                extend: Some("/v1/videos/extensions".to_string()),
            },
        })
    } else {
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
            tools: None,
            wallet_only: false,
            enabled: true,
            endpoints: MediaEndpoints {
                generate: Some("/v1/images/generations".to_string()),
                edit: Some("/v1/images/edits".to_string()),
                status: None,
                content: None,
                extend: None,
            },
        })
    }
}

fn infer_family(lower_id: &str) -> String {
    if lower_id.starts_with("grok") {
        "grok".to_string()
    } else if lower_id.starts_with("gpt-") || lower_id.starts_with("dall-e") || lower_id.starts_with("sora") {
        "openai".to_string()
    } else if lower_id.starts_with("seedream") || lower_id.starts_with("seedance") {
        "seed".to_string()
    } else if lower_id.starts_with("nano-banana") || lower_id.starts_with("veo") {
        "google".to_string()
    } else if lower_id.starts_with("wan") {
        "wan".to_string()
    } else if lower_id.starts_with("kling") {
        "kling".to_string()
    } else {
        lower_id
            .split('-')
            .next()
            .unwrap_or("unknown")
            .to_string()
    }
}

pub fn select_image_model<'a>(
    catalog: &'a MediaCatalog,
    requested: Option<&str>,
) -> Result<&'a MediaModelItem, String> {
    let candidates: Vec<&MediaModelItem> = catalog
        .items
        .iter()
        .filter(|item| item.enabled && item.kind.eq_ignore_ascii_case("image"))
        .collect();
    if candidates.is_empty() {
        return Err("No enabled image generation models are currently available.".to_string());
    }

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return match_requested_model(&candidates, req, "image");
    }

    // Prefer first enabled grok image model, otherwise first enabled image model.
    if let Some(grok) = candidates.iter().copied().find(|m| {
        m.family.eq_ignore_ascii_case("grok") || m.model.to_ascii_lowercase().starts_with("grok-")
    }) {
        return Ok(grok);
    }

    Ok(candidates[0])
}

pub fn select_video_model<'a>(
    catalog: &'a MediaCatalog,
    requested: Option<&str>,
) -> Result<&'a MediaModelItem, String> {
    let candidates: Vec<&MediaModelItem> = catalog
        .items
        .iter()
        .filter(|item| item.enabled && item.kind.eq_ignore_ascii_case("video"))
        .collect();
    if candidates.is_empty() {
        return Err("No enabled video generation models are currently available.".to_string());
    }

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return match_requested_model(&candidates, req, "video");
    }

    Ok(candidates[0])
}

fn match_requested_model<'a>(
    candidates: &[&'a MediaModelItem],
    req: &str,
    kind: &str,
) -> Result<&'a MediaModelItem, String> {
    if let Some(exact) = candidates
        .iter()
        .copied()
        .find(|m| m.model.eq_ignore_ascii_case(req))
    {
        return Ok(exact);
    }
    if let Some(by_family) = candidates
        .iter()
        .copied()
        .find(|m| m.family.eq_ignore_ascii_case(req))
    {
        return Ok(by_family);
    }
    let req_lower = req.to_ascii_lowercase();
    if let Some(by_prefix) = candidates
        .iter()
        .copied()
        .find(|m| m.model.to_ascii_lowercase().starts_with(&req_lower))
    {
        return Ok(by_prefix);
    }
    let available: Vec<&str> = candidates.iter().map(|m| m.model.as_str()).collect();
    Err(format!(
        "Requested {kind} model '{req}' is not enabled or unavailable. Available {kind} models: {}",
        available.join(", ")
    ))
}

pub fn estimate_image_cny(model: &MediaModelItem) -> Option<f64> {
    model.price_cny.map(round_cny)
}

pub fn estimate_video_cny(
    model: &MediaModelItem,
    resolution: &str,
    duration_seconds: u64,
) -> Option<f64> {
    if let Some(tiers) = model.tiers_cny.as_ref()
        && let Some(rate) = tiers.get(resolution).or_else(|| {
            tiers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(resolution))
                .map(|(_, v)| v)
        })
    {
        return Some(round_cny(rate * duration_seconds as f64));
    }
    model
        .price_cny
        .map(|rate| round_cny(rate * duration_seconds as f64))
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
        if let Some((canonical, _)) = tiers.iter().find(|(k, _)| k.eq_ignore_ascii_case("720p")) {
            return canonical.clone();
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
