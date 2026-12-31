use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use reqwest::blocking::Client;
use reqwest::blocking::multipart::{Form, Part};
use serde_json::{Value, json};

use crate::catalog::{
    CatalogCache, MediaCatalog, MediaModelItem, choose_video_duration, choose_video_resolution,
    estimate_image_cny, estimate_video_cny, select_image_model, select_video_model,
};
use crate::credentials::{
    ResolvedCredentials, is_loopback_url, redact_optional_secret, redact_secret,
    resolve_credentials, same_origin,
};

const MAX_INPUT_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
const DEFAULT_POLL_INTERVAL_MS: u64 = 5_000;
const DEFAULT_MAX_WAIT_SECS: u64 = 240;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

pub struct MediaRuntime {
    default_client: Client,
    loopback_client: Client,
    catalog_cache: CatalogCache,
}

impl MediaRuntime {
    pub fn new() -> Result<Self, String> {
        let user_agent = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
        let default_client = Client::builder()
            .user_agent(&user_agent)
            .build()
            .map_err(|e| format!("failed to initialize HTTP client: {e}"))?;
        let loopback_client = Client::builder()
            .user_agent(&user_agent)
            .no_proxy()
            .build()
            .map_err(|e| format!("failed to initialize loopback HTTP client: {e}"))?;
        Ok(Self {
            default_client,
            loopback_client,
            catalog_cache: CatalogCache::default(),
        })
    }

    fn client_for(&self, url: &str) -> &Client {
        if is_loopback_url(url) {
            &self.loopback_client
        } else {
            &self.default_client
        }
    }

    pub fn list_media_models(&self, args: &Value) -> Result<Value, String> {
        let kind_filter = opt_string(args, "kind").unwrap_or_else(|| "all".to_string());
        let kind_lower = kind_filter.to_ascii_lowercase();
        if !matches!(kind_lower.as_str(), "all" | "image" | "video") {
            return Err(format!(
                "Invalid 'kind' value '{kind_filter}'. Expected one of: all, image, video."
            ));
        }
        let family_filter = opt_string(args, "family").map(|s| s.to_ascii_lowercase());
        let refresh = opt_bool(args, "refresh").unwrap_or(false);

        let creds = resolve_credentials();
        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), &creds, refresh)?;

        let models: Vec<&MediaModelItem> = catalog
            .items
            .iter()
            .filter(|m| m.enabled)
            .filter(|m| kind_lower == "all" || m.kind.eq_ignore_ascii_case(&kind_lower))
            .filter(|m| {
                family_filter
                    .as_deref()
                    .is_none_or(|f| m.family.eq_ignore_ascii_case(f))
            })
            .collect();

        Ok(json!({
            "allowImages": catalog.allow_images,
            "allowVideos": catalog.allow_videos,
            "source": catalog.source,
            "pricingNote": catalog.pricing_note,
            "count": models.len(),
            "models": models,
        }))
    }

    pub fn generate_image(&self, args: &Value) -> Result<Value, String> {
        let prompt = req_non_empty_string(args, "prompt")?;
        let requested_model = opt_string(args, "model");
        let size = opt_string(args, "size");
        let aspect_ratio = opt_string(args, "aspect_ratio");
        let output_path = opt_string(args, "output_path");

        let creds = resolve_credentials();
        let api_key = creds.api_key_required()?.to_string();
        let result = self.generate_image_inner(
            &creds,
            &api_key,
            &prompt,
            requested_model.as_deref(),
            size.as_deref(),
            aspect_ratio.as_deref(),
            output_path.as_deref(),
        );
        result.map_err(|e| redact_secret(&e, &api_key))
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_image_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        prompt: &str,
        requested_model: Option<&str>,
        size: Option<&str>,
        aspect_ratio: Option<&str>,
        output_path: Option<&str>,
    ) -> Result<Value, String> {
        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        if !catalog.allow_images {
            return Err("Image generation is currently disabled by site policy (allowImages=false).".to_string());
        }
        let model = select_image_model(&catalog, requested_model)?;
        let endpoint = model
            .endpoints
            .generate
            .as_deref()
            .unwrap_or("/v1/images/generations");
        let url = join_url(&creds.gateway_base_url, endpoint);

        let mut body = json!({
            "model": model.model,
            "prompt": prompt,
            "response_format": "b64_json",
        });
        if let Some(s) = size {
            body["size"] = Value::String(s.to_string());
        }
        if let Some(ar) = aspect_ratio {
            body["aspect_ratio"] = Value::String(ar.to_string());
        }

        let resp = self
            .client_for(&url)
            .post(&url)
            .bearer_auth(api_key)
            .json(&body)
            .timeout(Duration::from_secs(180))
            .send()
            .map_err(|e| format!("Image generation request failed: {e}"))?;
        let resp_json = parse_json_response(resp, "Image generation", api_key)?;

        let bytes = self.extract_image_bytes(&resp_json, &creds.gateway_base_url, api_key)?;
        let (ext, mime_type) = detect_image_format(&bytes);
        let dest = resolve_output_path(output_path, "tm-image", ext)?;
        write_atomic(&dest, &bytes)?;

        Ok(json!({
            "model": model.model,
            "output_path": dest.to_string_lossy(),
            "bytes": bytes.len(),
            "mime_type": mime_type,
            "detected_extension": ext,
            "estimated_cny": estimate_image_cny(model),
            "wallet_only": model.wallet_only,
            "pricing_note": catalog.pricing_note,
        }))
    }

    pub fn edit_image(&self, args: &Value) -> Result<Value, String> {
        let image_path_str = req_non_empty_string(args, "image_path")?;
        let prompt = req_non_empty_string(args, "prompt")?;
        let requested_model = opt_string(args, "model");
        let size = opt_string(args, "size");
        let aspect_ratio = opt_string(args, "aspect_ratio");
        let output_path = opt_string(args, "output_path");

        let creds = resolve_credentials();
        let api_key = creds.api_key_required()?.to_string();
        let result = self.edit_image_inner(
            &creds,
            &api_key,
            &image_path_str,
            &prompt,
            requested_model.as_deref(),
            size.as_deref(),
            aspect_ratio.as_deref(),
            output_path.as_deref(),
        );
        result.map_err(|e| redact_secret(&e, &api_key))
    }

    #[allow(clippy::too_many_arguments)]
    fn edit_image_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        image_path_str: &str,
        prompt: &str,
        requested_model: Option<&str>,
        size: Option<&str>,
        aspect_ratio: Option<&str>,
        output_path: Option<&str>,
    ) -> Result<Value, String> {
        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        if !catalog.allow_images {
            return Err("Image generation/editing is currently disabled by site policy (allowImages=false).".to_string());
        }

        let (file_bytes, filename, mime) = read_input_image(Path::new(image_path_str))?;
        let model = select_image_model(&catalog, requested_model)?;
        let endpoint = model
            .endpoints
            .edit
            .as_deref()
            .unwrap_or("/v1/images/edits");
        let url = join_url(&creds.gateway_base_url, endpoint);

        let part = Part::bytes(file_bytes)
            .file_name(filename)
            .mime_str(mime)
            .map_err(|e| format!("Invalid MIME type '{mime}': {e}"))?;
        let mut form = Form::new()
            .text("model", model.model.clone())
            .text("prompt", prompt.to_string())
            .text("response_format", "b64_json")
            .part("image", part);
        if let Some(s) = size {
            form = form.text("size", s.to_string());
        }
        if let Some(ar) = aspect_ratio {
            form = form.text("aspect_ratio", ar.to_string());
        }

        let resp = self
            .client_for(&url)
            .post(&url)
            .bearer_auth(api_key)
            .multipart(form)
            .timeout(Duration::from_secs(180))
            .send()
            .map_err(|e| format!("Image edit request failed: {e}"))?;
        let resp_json = parse_json_response(resp, "Image edit", api_key)?;

        let bytes = self.extract_image_bytes(&resp_json, &creds.gateway_base_url, api_key)?;
        let (ext, mime_type) = detect_image_format(&bytes);
        let dest = resolve_output_path(output_path, "tm-edit", ext)?;
        write_atomic(&dest, &bytes)?;

        Ok(json!({
            "model": model.model,
            "output_path": dest.to_string_lossy(),
            "bytes": bytes.len(),
            "mime_type": mime_type,
            "detected_extension": ext,
            "estimated_cny": estimate_image_cny(model),
            "wallet_only": model.wallet_only,
            "pricing_note": catalog.pricing_note,
        }))
    }

    pub fn generate_video(&self, args: &Value) -> Result<Value, String> {
        let prompt = req_non_empty_string(args, "prompt")?;
        let requested_model = opt_string(args, "model");
        let requested_resolution = opt_string(args, "resolution");
        let requested_duration = opt_u64(args, "duration")?;
        let aspect_ratio = opt_string(args, "aspect_ratio");
        let image_path = opt_string(args, "image_path");
        let image_url = opt_string(args, "image_url");
        let output_path = opt_string(args, "output_path");
        let wait = opt_bool(args, "wait").unwrap_or(true);

        if image_path.is_some() && image_url.is_some() {
            return Err("Provide either 'image_path' or 'image_url', not both.".to_string());
        }

        let creds = resolve_credentials();
        let api_key = creds.api_key_required()?.to_string();
        let result = self.generate_video_inner(
            &creds,
            &api_key,
            &prompt,
            requested_model.as_deref(),
            requested_resolution.as_deref(),
            requested_duration,
            aspect_ratio.as_deref(),
            image_path.as_deref(),
            image_url.as_deref(),
            output_path.as_deref(),
            wait,
        );
        result.map_err(|e| redact_secret(&e, &api_key))
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_video_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        prompt: &str,
        requested_model: Option<&str>,
        requested_resolution: Option<&str>,
        requested_duration: Option<u64>,
        aspect_ratio: Option<&str>,
        image_path: Option<&str>,
        image_url: Option<&str>,
        output_path: Option<&str>,
        wait: bool,
    ) -> Result<Value, String> {
        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        if !catalog.allow_videos {
            return Err("Video generation is currently disabled by site policy (allowVideos=false).".to_string());
        }
        let model = select_video_model(&catalog, requested_model)?;
        let resolution = choose_video_resolution(model, requested_resolution);
        let duration = choose_video_duration(model, requested_duration)?;
        let estimated_cny = estimate_video_cny(model, &resolution, duration);

        let effective_image_url = if let Some(path_str) = image_path {
            let (bytes, _name, mime) = read_input_image(Path::new(path_str))?;
            let encoded = BASE64_STANDARD.encode(&bytes);
            Some(format!("data:{mime};base64,{encoded}"))
        } else {
            image_url.map(str::to_string)
        };

        let gen_endpoint = model
            .endpoints
            .generate
            .as_deref()
            .unwrap_or("/v1/videos/generations");
        let gen_url = join_url(&creds.gateway_base_url, gen_endpoint);

        let mut body = json!({
            "model": model.model,
            "prompt": prompt,
            "resolution": resolution,
            "duration": duration,
        });
        if let Some(ar) = aspect_ratio {
            body["aspect_ratio"] = Value::String(ar.to_string());
        }
        if let Some(img) = effective_image_url {
            body["image_url"] = Value::String(img);
        }

        let resp = self
            .client_for(&gen_url)
            .post(&gen_url)
            .bearer_auth(api_key)
            .json(&body)
            .timeout(Duration::from_secs(60))
            .send()
            .map_err(|e| format!("Video generation submit failed: {e}"))?;
        let submit_json = parse_json_response(resp, "Video generation submit", api_key)?;

        let request_id = extract_request_id(&submit_json).ok_or_else(|| {
            "Video generation response did not include a request_id / id / task_id.".to_string()
        })?;

        if !wait {
            return Ok(pending_video_response(
                &request_id,
                &model.model,
                Some(&resolution),
                Some(duration),
                estimated_cny,
                model.wallet_only,
                "Video job submitted. Call get_video_task with this request_id to check status and download the MP4.",
            ));
        }

        self.poll_and_download_video(
            creds,
            api_key,
            model,
            &request_id,
            Some(&resolution),
            Some(duration),
            estimated_cny,
            output_path,
            true,
        )
    }

    pub fn get_video_task(&self, args: &Value) -> Result<Value, String> {
        let request_id = req_non_empty_string(args, "request_id")?;
        let requested_model = opt_string(args, "model");
        let output_path = opt_string(args, "output_path");
        let wait = opt_bool(args, "wait").unwrap_or(false);

        let creds = resolve_credentials();
        let api_key = creds.api_key_required()?.to_string();
        let result = self.get_video_task_inner(
            &creds,
            &api_key,
            &request_id,
            requested_model.as_deref(),
            output_path.as_deref(),
            wait,
        );
        result.map_err(|e| redact_secret(&e, &api_key))
    }

    fn get_video_task_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        request_id: &str,
        requested_model: Option<&str>,
        output_path: Option<&str>,
        wait: bool,
    ) -> Result<Value, String> {
        let catalog_opt = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)
            .ok();
        let model_opt = catalog_opt
            .as_ref()
            .and_then(|cat| resolve_optional_video_model(cat, requested_model));

        let fallback_endpoints = default_video_model_stub();
        let model = model_opt.unwrap_or(&fallback_endpoints);
        let model_name = if model_opt.is_some() {
            model.model.as_str()
        } else {
            requested_model.unwrap_or("video")
        };

        let mut result = self.poll_and_download_video(
            creds,
            api_key,
            model,
            request_id,
            None,
            None,
            None,
            output_path,
            wait,
        )?;
        if result.get("model").is_none()
            && let Some(obj) = result.as_object_mut()
        {
            obj.insert("model".to_string(), Value::String(model_name.to_string()));
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_and_download_video(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        model: &MediaModelItem,
        request_id: &str,
        resolution: Option<&str>,
        duration: Option<u64>,
        estimated_cny: Option<f64>,
        output_path: Option<&str>,
        wait: bool,
    ) -> Result<Value, String> {
        let encoded_id = encode_path_segment(request_id);
        let status_tmpl = model
            .endpoints
            .status
            .as_deref()
            .unwrap_or("/v1/videos/{request_id}");
        let status_path = status_tmpl.replace("{request_id}", &encoded_id);
        let status_url = join_url(&creds.gateway_base_url, &status_path);

        let content_tmpl = model
            .endpoints
            .content
            .as_deref()
            .unwrap_or("/v1/videos/{request_id}/content");
        let content_path = content_tmpl.replace("{request_id}", &encoded_id);
        let content_url = join_url(&creds.gateway_base_url, &content_path);

        let poll_interval = poll_interval_from_env();
        let max_wait = max_wait_from_env();
        let started = Instant::now();

        loop {
            let resp = self
                .client_for(&status_url)
                .get(&status_url)
                .bearer_auth(api_key)
                .timeout(Duration::from_secs(60))
                .send()
                .map_err(|e| {
                    format!("Video status check failed for request_id '{request_id}': {e}")
                })?;
            let status_json = parse_json_response(resp, "Video status check", api_key)?;
            let status_raw = extract_status(&status_json).unwrap_or_else(|| "pending".to_string());
            let status_lower = status_raw.to_ascii_lowercase();

            if is_video_success(&status_lower) {
                let fallback_video_url = extract_video_url(&status_json);
                let bytes = self.download_video_bytes(
                    &content_url,
                    fallback_video_url.as_deref(),
                    &creds.gateway_base_url,
                    api_key,
                )?;
                let dest = resolve_output_path(output_path, "tm-video", "mp4")?;
                write_atomic(&dest, &bytes)?;

                return Ok(json!({
                    "status": "done",
                    "request_id": request_id,
                    "model": model.model,
                    "resolution": resolution,
                    "duration": duration,
                    "output_path": dest.to_string_lossy(),
                    "bytes": bytes.len(),
                    "estimated_cny": estimated_cny,
                    "wallet_only": model.wallet_only,
                }));
            }

            if is_video_failure(&status_lower) {
                let detail = extract_error_message(&status_json)
                    .unwrap_or_else(|| format!("Video task ended with status '{status_raw}'"));
                return Err(format!(
                    "Video job '{request_id}' failed ({status_raw}): {detail}"
                ));
            }

            if !wait {
                return Ok(pending_video_response(
                    request_id,
                    &model.model,
                    resolution,
                    duration,
                    estimated_cny,
                    model.wallet_only,
                    &format!(
                        "Video job is still '{status_raw}'. Call get_video_task with request_id '{request_id}' later to retrieve the MP4."
                    ),
                ));
            }

            if started.elapsed() >= max_wait {
                return Ok(pending_video_response(
                    request_id,
                    &model.model,
                    resolution,
                    duration,
                    estimated_cny,
                    model.wallet_only,
                    &format!(
                        "Timed out waiting after {}s while job status is '{status_raw}'. The paid job is still running — call get_video_task with request_id '{request_id}' later to download the MP4.",
                        max_wait.as_secs()
                    ),
                ));
            }

            let remaining = max_wait.saturating_sub(started.elapsed());
            std::thread::sleep(poll_interval.min(remaining));
        }
    }

    fn extract_image_bytes(
        &self,
        resp_json: &Value,
        gateway_base_url: &str,
        api_key: &str,
    ) -> Result<Vec<u8>, String> {
        let first = resp_json
            .get("data")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| "Image API response missing data[0].".to_string())?;

        if let Some(b64) = first
            .get("b64_json")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let payload = strip_data_url_prefix(b64);
            let bytes = BASE64_STANDARD
                .decode(payload)
                .map_err(|e| format!("Failed to decode base64 image data: {e}"))?;
            if bytes.is_empty() {
                return Err("Decoded image payload is empty.".to_string());
            }
            return Ok(bytes);
        }

        if let Some(img_url) = first
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let bytes = self.download_url_bytes(img_url, gateway_base_url, api_key, "image")?;
            return Ok(bytes);
        }

        Err("Image API response data[0] contains neither b64_json nor url.".to_string())
    }

    fn download_video_bytes(
        &self,
        content_url: &str,
        fallback_video_url: Option<&str>,
        gateway_base_url: &str,
        api_key: &str,
    ) -> Result<Vec<u8>, String> {
        let content_res = self
            .client_for(content_url)
            .get(content_url)
            .bearer_auth(api_key)
            .timeout(Duration::from_secs(180))
            .send()
            .map_err(|e| format!("Video content download failed: {e}"))
            .and_then(|resp| {
                let status = resp.status();
                let is_json = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));
                let bytes = resp
                    .bytes()
                    .map_err(|e| format!("Failed reading video response body: {e}"))?
                    .to_vec();
                if !status.is_success() {
                    let msg = summarize_http_error(status.as_u16(), &bytes, api_key);
                    return Err(format!("Video content download failed: {msg}"));
                }
                if is_json || bytes.trim_ascii_start().starts_with(b"{") {
                    let parsed: Value = serde_json::from_slice(&bytes)
                        .map_err(|e| format!("Video content endpoint returned invalid JSON: {e}"))?;
                    let redirect_url = extract_video_url(&parsed).ok_or_else(|| {
                        "Video content endpoint returned JSON without a downloadable video URL."
                            .to_string()
                    })?;
                    return self.download_url_bytes(&redirect_url, gateway_base_url, api_key, "video");
                }
                if bytes.is_empty() {
                    return Err("Downloaded video file is empty.".to_string());
                }
                Ok(bytes)
            });

        match content_res {
            Ok(bytes) => Ok(bytes),
            Err(primary_err) => {
                if let Some(url) = fallback_video_url {
                    self.download_url_bytes(url, gateway_base_url, api_key, "video")
                        .map_err(|fallback_err| format!("{primary_err}; fallback URL failed: {fallback_err}"))
                } else {
                    Err(primary_err)
                }
            }
        }
    }

    fn download_url_bytes(
        &self,
        url: &str,
        gateway_base_url: &str,
        api_key: &str,
        label: &str,
    ) -> Result<Vec<u8>, String> {
        let mut req = self
            .client_for(url)
            .get(url)
            .timeout(Duration::from_secs(180));
        // Only attach Bearer auth when downloading from the same origin as the gateway.
        if same_origin(url, gateway_base_url) {
            req = req.bearer_auth(api_key);
        }
        let resp = req
            .send()
            .map_err(|e| format!("Failed downloading {label} URL: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .map_err(|e| format!("Failed reading downloaded {label} body: {e}"))?
            .to_vec();
        if !status.is_success() {
            let msg = summarize_http_error(status.as_u16(), &bytes, api_key);
            return Err(format!("Failed downloading {label}: {msg}"));
        }
        if bytes.is_empty() {
            return Err(format!("Downloaded {label} payload is empty."));
        }
        Ok(bytes)
    }
}

fn resolve_optional_video_model<'a>(
    catalog: &'a MediaCatalog,
    requested: Option<&str>,
) -> Option<&'a MediaModelItem> {
    if let Some(req) = requested {
        select_video_model(catalog, Some(req)).ok()
    } else {
        select_video_model(catalog, None).ok()
    }
}

fn default_video_model_stub() -> MediaModelItem {
    MediaModelItem {
        model: "video".to_string(),
        name: "video".to_string(),
        family: "video".to_string(),
        kind: "video".to_string(),
        unit: "per_second".to_string(),
        price_cny: None,
        tiers_cny: None,
        min_duration_seconds: None,
        max_duration_seconds: None,
        default_duration_seconds: None,
        spec: None,
        tools: None,
        wallet_only: false,
        enabled: true,
        endpoints: crate::catalog::MediaEndpoints {
            generate: Some("/v1/videos/generations".to_string()),
            edit: Some("/v1/videos/edits".to_string()),
            status: Some("/v1/videos/{request_id}".to_string()),
            content: Some("/v1/videos/{request_id}/content".to_string()),
            extend: Some("/v1/videos/extensions".to_string()),
        },
    }
}

fn pending_video_response(
    request_id: &str,
    model: &str,
    resolution: Option<&str>,
    duration: Option<u64>,
    estimated_cny: Option<f64>,
    wallet_only: bool,
    message: &str,
) -> Value {
    json!({
        "status": "pending",
        "request_id": request_id,
        "model": model,
        "resolution": resolution,
        "duration": duration,
        "estimated_cny": estimated_cny,
        "wallet_only": wallet_only,
        "message": message,
    })
}

fn parse_json_response(
    resp: reqwest::blocking::Response,
    action: &str,
    api_key: &str,
) -> Result<Value, String> {
    let status = resp.status();
    let bytes = resp
        .bytes()
        .map_err(|e| format!("{action} failed reading response body: {e}"))?;
    if !status.is_success() {
        let detail = summarize_http_error(status.as_u16(), &bytes, api_key);
        return Err(format!("{action} failed: {detail}"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("{action} returned invalid JSON: {e}"))
}

fn summarize_http_error(status: u16, body: &[u8], api_key: &str) -> String {
    if let Ok(parsed) = serde_json::from_slice::<Value>(body)
        && let Some(msg) = extract_error_message(&parsed)
    {
        return format!("HTTP {status} — {}", redact_secret(&msg, api_key));
    }
    let text = String::from_utf8_lossy(body);
    let compact = text.trim();
    if compact.is_empty() {
        return format!("HTTP {status}");
    }
    let snippet: String = compact.chars().take(400).collect();
    format!("HTTP {status} — {}", redact_optional_secret(&snippet, Some(api_key)))
}

fn read_input_image(path: &Path) -> Result<(Vec<u8>, String, &'static str), String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Cannot read image_path '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "image_path '{}' is not a regular file.",
            path.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!("image_path '{}' is empty.", path.display()));
    }
    if meta.len() > MAX_INPUT_IMAGE_BYTES {
        return Err(format!(
            "image_path '{}' is {} bytes, exceeding the 25 MB limit.",
            path.display(),
            meta.len()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed reading image_path '{}': {e}", path.display()))?;
    let mime = infer_image_mime(path, &bytes).ok_or_else(|| {
        format!(
            "Unsupported image format for '{}'. Supported formats: PNG, JPEG, WebP.",
            path.display()
        )
    })?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| match mime {
            "image/jpeg" => "image.jpg".to_string(),
            "image/webp" => "image.webp".to_string(),
            _ => "image.png".to_string(),
        });
    Ok((bytes, filename, mime))
}

pub fn detect_image_format(bytes: &[u8]) -> (&'static str, &'static str) {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return ("jpg", "image/jpeg");
    }
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return ("png", "image/png");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return ("webp", "image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return ("gif", "image/gif");
    }
    ("png", "image/png")
}

fn infer_image_mime(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

fn resolve_output_path(
    requested: Option<&str>,
    default_prefix: &str,
    default_ext: &str,
) -> Result<PathBuf, String> {
    let raw = match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => {
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            PathBuf::from(format!("{default_prefix}-{ms}.{default_ext}"))
        }
    };
    let abs = if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Failed resolving current directory: {e}"))?
            .join(raw)
    };
    if let Some(parent) = abs.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed creating output directory '{}': {e}",
                parent.display()
            )
        })?;
    }
    Ok(abs)
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".tm-media-{pid}-{seq}.tmp");
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), String> {
        let mut f = File::create(&tmp_path).map_err(|e| {
            format!("Failed creating temp file '{}': {e}", tmp_path.display())
        })?;
        f.write_all(bytes)
            .map_err(|e| format!("Failed writing temp file '{}': {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("Failed syncing temp file '{}': {e}", tmp_path.display()))?;
        drop(f);
        fs::rename(&tmp_path, dest).map_err(|e| {
            format!("Failed moving output file to '{}': {e}", dest.display())
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn join_url(base: &str, endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let clean_base = base.trim_end_matches('/');
    if trimmed.starts_with('/') {
        format!("{clean_base}{trimmed}")
    } else {
        format!("{clean_base}/{trimmed}")
    }
}

fn encode_path_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn strip_data_url_prefix(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("data:")
        && let Some((_meta, payload)) = rest.split_once(";base64,")
    {
        return payload;
    }
    s
}

pub fn extract_request_id(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["request_id"],
        &["id"],
        &["task_id"],
        &["data", "request_id"],
        &["data", "id"],
        &["data", "task_id"],
        &["video", "request_id"],
        &["video", "id"],
        &["video", "task_id"],
    ];
    find_non_empty_string_at_paths(v, paths)
}

pub fn extract_status(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["status"],
        &["state"],
        &["data", "status"],
        &["data", "state"],
        &["video", "status"],
        &["video", "state"],
    ];
    find_non_empty_string_at_paths(v, paths)
}

pub fn extract_video_url(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["video", "url"],
        &["url"],
        &["data", "video", "url"],
        &["data", "url"],
        &["output", "url"],
        &["content_url"],
    ];
    find_non_empty_string_at_paths(v, paths)
}

pub fn extract_error_message(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["error", "message"],
        &["error"],
        &["message"],
        &["detail"],
        &["data", "error", "message"],
        &["data", "error"],
        &["data", "message"],
        &["video", "error", "message"],
        &["video", "error"],
    ];
    find_non_empty_string_at_paths(v, paths)
}

fn find_non_empty_string_at_paths(root: &Value, paths: &[&[&str]]) -> Option<String> {
    for path in paths {
        let mut cur = root;
        for key in *path {
            cur = match cur.get(*key) {
                Some(next) => next,
                None => {
                    cur = &Value::Null;
                    break;
                }
            };
        }
        if let Some(s) = cur.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

fn is_video_success(status_lower: &str) -> bool {
    matches!(status_lower, "done" | "completed" | "succeeded" | "success")
}

fn is_video_failure(status_lower: &str) -> bool {
    matches!(
        status_lower,
        "failed" | "error" | "cancelled" | "canceled" | "expired" | "rejected"
    )
}

fn poll_interval_from_env() -> Duration {
    let ms = std::env::var("TM_MEDIA_POLL_INTERVAL_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_POLL_INTERVAL_MS)
        .max(10);
    Duration::from_millis(ms)
}

fn max_wait_from_env() -> Duration {
    let secs = std::env::var("TM_MEDIA_MAX_WAIT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_WAIT_SECS)
        .max(1);
    Duration::from_secs(secs)
}

fn req_non_empty_string(args: &Value, key: &str) -> Result<String, String> {
    let val = args
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Missing or empty required string argument '{key}'."))?;
    Ok(val.to_string())
}

fn opt_string(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| format!("Argument '{key}' must be a positive integer."))
            .map(Some),
        Some(_) => Err(format!("Argument '{key}' must be an integer.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use tempfile::TempDir;

    const SAMPLE_JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
    const SAMPLE_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    const SAMPLE_WEBP: &[u8] = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
    const SAMPLE_GIF87A: &[u8] = b"GIF87a\x01\x00\x01\x00";
    const SAMPLE_GIF89A: &[u8] = b"GIF89a\x01\x00\x01\x00";

    #[test]
    fn detect_image_format_handles_magic_bytes_and_fallback() {
        assert_eq!(detect_image_format(SAMPLE_JPEG), ("jpg", "image/jpeg"));
        assert_eq!(detect_image_format(SAMPLE_PNG), ("png", "image/png"));
        assert_eq!(detect_image_format(SAMPLE_WEBP), ("webp", "image/webp"));
        assert_eq!(detect_image_format(SAMPLE_GIF87A), ("gif", "image/gif"));
        assert_eq!(detect_image_format(SAMPLE_GIF89A), ("gif", "image/gif"));
        // RIFF container that is not WEBP (e.g. WAV) falls back to png
        assert_eq!(detect_image_format(b"RIFF\x24\x00\x00\x00WAVEfmt "), ("png", "image/png"));
        assert_eq!(detect_image_format(b"unknown-bytes"), ("png", "image/png"));
        assert_eq!(detect_image_format(b""), ("png", "image/png"));
    }

    #[test]
    fn resolve_output_path_matches_detected_ext_and_respects_explicit_path() {
        let tmp = TempDir::new().unwrap();
        let (ext, mime) = detect_image_format(SAMPLE_JPEG);
        assert_eq!((ext, mime), ("jpg", "image/jpeg"));

        let auto_path = resolve_output_path(None, "tm-image", ext).unwrap();
        assert_eq!(auto_path.extension().and_then(|s| s.to_str()), Some("jpg"));
        assert!(
            auto_path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("tm-image-") && n.ends_with(".jpg"))
        );

        let explicit = tmp.path().join("nested").join("caller-choice.png");
        let resolved_explicit =
            resolve_output_path(Some(explicit.to_str().unwrap()), "tm-image", ext).unwrap();
        assert_eq!(resolved_explicit, explicit);
        assert_eq!(
            resolved_explicit.extension().and_then(|s| s.to_str()),
            Some("png")
        );
    }

    #[test]
    fn generate_image_inner_preserves_explicit_path_and_reports_detected_jpeg() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let b64_jpeg = BASE64_STANDARD.encode(SAMPLE_JPEG);

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut discard = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut discard);
                }

                let body = if req_line.contains("/api/media-pricing") {
                    json!({
                        "allowImages": true,
                        "allowVideos": true,
                        "items": [{
                            "model": "grok-imagine-image-2.0",
                            "name": "Grok Imagine 2.0",
                            "family": "grok",
                            "kind": "image",
                            "unit": "per_image",
                            "priceCny": 0.03,
                            "walletOnly": false,
                            "enabled": true,
                            "endpoints": {
                                "generate": "/v1/images/generations",
                                "edit": "/v1/images/edits"
                            }
                        }]
                    })
                    .to_string()
                } else {
                    json!({ "data": [{ "b64_json": b64_jpeg }] }).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let tmp = TempDir::new().unwrap();
        let explicit_path = tmp.path().join("explicit-name.png");
        let base_url = format!("http://{addr}");
        let creds = ResolvedCredentials {
            gateway_base_url: base_url.clone(),
            site_url: base_url,
            api_key: Some("sk-unit-test-key".to_string()),
            source: "test".to_string(),
        };
        let rt = MediaRuntime::new().unwrap();
        let out = rt
            .generate_image_inner(
                &creds,
                "sk-unit-test-key",
                "a sunset",
                None,
                None,
                None,
                Some(explicit_path.to_str().unwrap()),
            )
            .unwrap();
        server.join().unwrap();

        assert_eq!(out["output_path"], explicit_path.to_string_lossy().as_ref());
        assert_eq!(out["mime_type"], "image/jpeg");
        assert_eq!(out["detected_extension"], "jpg");
        assert_eq!(fs::read(&explicit_path).unwrap(), SAMPLE_JPEG);
    }
}
