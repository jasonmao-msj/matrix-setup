mod compact;
pub mod v2;
mod v2_assets;

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use reqwest::blocking::Client;
use reqwest::blocking::multipart::{Form, Part};
use serde_json::{Map, Value, json};

use crate::catalog::{
    CatalogCache, MediaCatalog, MediaModelItem, choose_video_duration, choose_video_resolution,
    estimate_3d_cny, estimate_audio_cny_with_duration, estimate_image_cny, estimate_video_cny,
    model_matches_operation_filter, select_model, validate_relative_endpoint,
};
use crate::credentials::{
    ResolvedCredentials, is_loopback_url, redact_optional_secret, redact_secret,
    Host, media_credentials, same_origin,
};

const MAX_INPUT_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_INPUT_VIDEO_BYTES: u64 = 50 * 1024 * 1024;
const MAX_INPUT_MEDIA_BYTES: u64 = 50 * 1024 * 1024;
const MAX_REFERENCE_IMAGES: usize = 8;
const DEFAULT_POLL_INTERVAL_MS: u64 = 5_000;
const DEFAULT_MAX_WAIT_SECS: u64 = 240;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(super) enum MediaCallError {
    LocalRejected(String),
    HttpRejected {
        status: u16,
        detail: Option<String>,
        legacy: String,
    },
    TaskFailed {
        request_id: String,
        detail: String,
        legacy: String,
    },
    Uncertain {
        status: Option<u16>,
        request_id: Option<String>,
        legacy: String,
    },
}

impl MediaCallError {
    pub(super) fn legacy_message(self) -> String {
        match self {
            Self::LocalRejected(msg) => msg,
            Self::HttpRejected { legacy, .. }
            | Self::TaskFailed { legacy, .. }
            | Self::Uncertain { legacy, .. } => legacy,
        }
    }
}

impl From<String> for MediaCallError {
    fn from(msg: String) -> Self {
        Self::LocalRejected(msg)
    }
}

pub(super) fn is_definite_rejection_status(status: u16) -> bool {
    matches!(status, 400 | 401 | 402 | 403 | 404 | 413 | 422 | 429)
}

pub(super) fn extract_json_error_detail(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| extract_error_message(&v))
}

struct DownloadedBytes {
    bytes: Vec<u8>,
    content_type: Option<String>,
    source_url: Option<String>,
}

struct TaskPollContext<'a> {
    tool_name: &'a str,
    request_id: &'a str,
    model_name: &'a str,
    kind: &'a str,
    operation: Option<&'a str>,
    status_template: &'a str,
    content_template: Option<&'a str>,
    resolution: Option<&'a str>,
    duration: Option<u64>,
    estimated_cny: Option<f64>,
    wallet_only: bool,
    pricing_note: Option<&'a str>,
    output_path: Option<&'a str>,
    output_dir: Option<&'a str>,
    default_prefix: &'a str,
    format_hint: Option<&'a str>,
    wait: bool,
}

pub struct MediaRuntime {
    pub(crate) host: Option<Host>,
    default_client: Client,
    loopback_client: Client,
    catalog_cache: CatalogCache,
    compact: compact::Session,
    v2: v2::V2Session,
}

impl MediaRuntime {
    pub fn new(host: Option<Host>) -> Result<Self, String> {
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
            host,
            default_client,
            loopback_client,
            catalog_cache: CatalogCache::default(),
            compact: compact::Session::default(),
            v2: v2::V2Session::default(),
        })
    }

    fn client_for(&self, url: &str) -> &Client {
        if is_loopback_url(url) {
            &self.loopback_client
        } else {
            &self.default_client
        }
    }

    pub fn catalog_for_discovery(&self) -> Option<MediaCatalog> {
        let creds = media_credentials(self.host);
        self.catalog_cache
            .get_for_discovery(&|u| self.client_for(u), &creds)
    }

    pub fn list_media_models(&self, args: &Value, legacy: bool) -> Result<Value, String> {
        let kind_filter = opt_string(args, "kind").unwrap_or_else(|| "all".to_string());
        let kind_lower = kind_filter.to_ascii_lowercase();
        let family_filter = opt_string(args, "family").map(|s| s.to_ascii_lowercase());
        let operation_filter = opt_string(args, "operation");
        let refresh = opt_bool(args, "refresh").unwrap_or(false);

        let creds = media_credentials(self.host);
        let catalog = if legacy {
            self.catalog_cache.get_or_fetch(&|u| self.client_for(u), &creds, refresh)?
        } else {
            // Hidden legacy calls in compact mode get the live classic feed only.
            compact::classic_catalog(&creds)?
        };

        let models: Vec<&MediaModelItem> = catalog
            .items
            .iter()
            .filter(|m| m.enabled && !m.requires_quote() && check_policy_for_kind(&catalog, &m.kind).is_ok())
            .filter(|m| kind_lower == "all" || m.kind.eq_ignore_ascii_case(&kind_lower))
            .filter(|m| {
                family_filter
                    .as_deref()
                    .is_none_or(|f| m.family.eq_ignore_ascii_case(f))
            })
            .filter(|m| {
                operation_filter
                    .as_deref()
                    .is_none_or(|op| model_matches_operation_filter(m, op))
            })
            .collect();

        Ok(json!({
            "allowImages": catalog.allow_images,
            "allowVideos": catalog.allow_videos,
            "allowAudio": catalog.allow_audio,
            "allow3d": catalog.allow_3d,
            "schemaVersion": catalog.schema_version,
            "source": catalog.source,
            "pricingNote": catalog.pricing_note,
            "count": models.len(),
            "models": models,
        }))
    }

    pub fn generate_image(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result =
            self.run_image_request(&creds, &api_key, args, "generate_image", None, "tm-image");
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    pub fn edit_image(&self, args: &Value) -> Result<Value, String> {
        // Keep backward-compatible required fields validation on edit_image.
        let _ = req_non_empty_string(args, "image_path")?;
        let _ = req_non_empty_string(args, "prompt")?;
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result = self.run_image_request(
            &creds,
            &api_key,
            args,
            "edit_image",
            Some("image_to_image"),
            "tm-edit",
        );
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    fn run_image_request(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        args: &Value,
        tool_name: &str,
        forced_operation: Option<&str>,
        default_prefix: &str,
    ) -> Result<Value, MediaCallError> {
        let prompt = opt_string(args, "prompt");
        let requested_model = opt_string(args, "model");
        let size = opt_string(args, "size");
        let resolution = opt_string(args, "resolution");
        let aspect_ratio = opt_string(args, "aspect_ratio");
        let output_path = opt_string(args, "output_path");
        let output_dir = opt_string(args, "output_dir");
        let wait = opt_bool(args, "wait").unwrap_or(true);
        let requested_n = opt_u64(args, "n")?;
        if let Some(n) = requested_n
            && !(1..=4).contains(&n)
        {
            return Err(format!("Argument 'n' must be between 1 and 4 (got {n}).").into());
        }
        let extra_params = opt_object(args, "extra_params")?;

        let mut local_image_paths = Vec::new();
        if let Some(p) = opt_string(args, "image_path") {
            local_image_paths.push(p);
        }
        local_image_paths.extend(opt_string_array(args, "image_paths")?);

        let mut remote_image_urls = Vec::new();
        if let Some(u) = opt_string(args, "image_url") {
            remote_image_urls.push(u);
        }
        remote_image_urls.extend(opt_string_array(args, "image_urls")?);

        for entry in opt_string_or_array(args, "image")? {
            push_media_ref(entry, &mut local_image_paths, &mut remote_image_urls);
        }
        for entry in opt_string_or_array(args, "images")? {
            push_media_ref(entry, &mut local_image_paths, &mut remote_image_urls);
        }

        let mut mask_local_path = None;
        let mut mask_remote_url = None;
        if let Some(mask_ref) = opt_string(args, "mask_path").or_else(|| opt_string(args, "mask")) {
            if is_remote_media_ref(&mask_ref) {
                mask_remote_url = Some(mask_ref);
            } else {
                mask_local_path = Some(mask_ref);
            }
        }

        let total_images = local_image_paths.len() + remote_image_urls.len();
        if total_images > MAX_REFERENCE_IMAGES {
            return Err(format!(
                "Too many input images ({total_images}): at most {MAX_REFERENCE_IMAGES} images are supported."
            )
            .into());
        }

        let has_mask = mask_local_path.is_some() || mask_remote_url.is_some();
        let operation = forced_operation
            .map(normalize_image_operation)
            .or_else(|| opt_string(args, "operation").map(|op| normalize_image_operation(&op)))
            .unwrap_or_else(|| {
                if total_images > 0 || has_mask {
                    "image_to_image".to_string()
                } else {
                    "text_to_image".to_string()
                }
            });
        let op_lower = operation.to_ascii_lowercase();

        if matches!(op_lower.as_str(), "text_to_image" | "image_to_image")
            && prompt.as_deref().is_none()
        {
            return Err("Missing or empty required string argument 'prompt'.".to_string().into());
        }
        if matches!(
            op_lower.as_str(),
            "image_to_image" | "image_upscale" | "image_cutout"
        ) && total_images == 0
        {
            return Err(format!(
                "Operation '{operation}' requires at least one input image via 'image', 'images', 'image_path', or 'image_url'."
            )
            .into());
        }

        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        check_policy_for_kind(&catalog, "image")?;

        let model = select_model(
            &catalog,
            Some("image"),
            requested_model.as_deref(),
            Some(&operation),
        )?;

        let fallback_ep = match op_lower.as_str() {
            "image_to_image" => "/v1/images/edits",
            "image_upscale" => "/v1/images/upscale",
            "image_cutout" => "/v1/images/cutout",
            _ => "/v1/images/generations",
        };
        let endpoint = model.resolve_endpoint(Some(&operation), fallback_ep)?;
        let url = join_url(&creds.gateway_base_url, &endpoint);

        let effective_n = requested_n.unwrap_or(1);
        let tier_hint = resolution.as_deref().or(size.as_deref());
        let estimated_cny = estimate_image_cny(model, tier_hint, effective_n);

        // Use multipart/form-data for local-only image_to_image edits when extra_params has only scalars
        // (100% compatible with OpenAI /v1/images/edits and existing edit_image callers).
        let use_multipart = total_images > 0
            && remote_image_urls.is_empty()
            && mask_remote_url.is_none()
            && op_lower == "image_to_image"
            && extra_params.is_none_or(all_scalar_values);

        let resp = if use_multipart {
            let mut form = Form::new()
                .text("model", model.model.clone())
                .text("response_format", "b64_json");
            if let Some(p) = prompt.as_deref() {
                form = form.text("prompt", p.to_string());
            }
            if let Some(s) = size.as_deref() {
                form = form.text("size", s.to_string());
            }
            if let Some(r) = resolution.as_deref() {
                form = form.text("resolution", r.to_string());
            }
            if let Some(ar) = aspect_ratio.as_deref() {
                form = form.text("aspect_ratio", ar.to_string());
            }
            if let Some(n) = requested_n {
                form = form.text("n", n.to_string());
            }
            if let Some(extra) = extra_params {
                for (k, v) in extra {
                    if let Some(s) = scalar_to_form_string(v) {
                        form = form.text(k.clone(), s);
                    }
                }
            }
            let part_name = if local_image_paths.len() > 1 {
                "image[]"
            } else {
                "image"
            };
            for path_str in &local_image_paths {
                let resolved = resolve_local_path_ref(path_str)?;
                let (file_bytes, filename, mime) = read_input_image(&resolved)?;
                let part = Part::bytes(file_bytes)
                    .file_name(filename)
                    .mime_str(mime)
                    .map_err(|e| format!("Invalid MIME type '{mime}': {e}"))?;
                form = form.part(part_name, part);
            }
            if let Some(mask_str) = mask_local_path.as_deref() {
                let resolved = resolve_local_path_ref(mask_str)?;
                let (mask_bytes, filename, mime) = read_input_image(&resolved)?;
                let part = Part::bytes(mask_bytes)
                    .file_name(filename)
                    .mime_str(mime)
                    .map_err(|e| format!("Invalid MIME type '{mime}': {e}"))?;
                form = form.part("mask", part);
            }
            let req = attach_mcp_headers(
                self.client_for(&url)
                    .post(&url)
                    .bearer_auth(api_key)
                    .multipart(form)
                    .timeout(Duration::from_secs(180)),
                &url,
                &creds.gateway_base_url,
                tool_name,
                &operation,
            );
            req.send().map_err(|e| MediaCallError::Uncertain {
                status: None,
                request_id: None,
                legacy: format!("Image request failed: {e}"),
            })?
        } else {
            let mut body = json!({
                "model": model.model,
                "response_format": "b64_json",
            });
            if let Some(p) = prompt.as_deref() {
                body["prompt"] = Value::String(p.to_string());
            }
            if let Some(s) = size.as_deref() {
                body["size"] = Value::String(s.to_string());
            }
            if let Some(r) = resolution.as_deref() {
                body["resolution"] = Value::String(r.to_string());
            }
            if let Some(ar) = aspect_ratio.as_deref() {
                body["aspect_ratio"] = Value::String(ar.to_string());
            }
            if let Some(n) = requested_n {
                body["n"] = json!(n);
            }

            let is_grok_model = model.model.to_ascii_lowercase().contains("grok")
                || model.family.eq_ignore_ascii_case("grok");
            let use_openai_edit_schema = op_lower == "image_to_image" && !is_grok_model;

            if total_images > 0 {
                let mut encoded_urls = Vec::with_capacity(total_images);
                for path_str in &local_image_paths {
                    let resolved = resolve_local_path_ref(path_str)?;
                    let (bytes, _name, mime) = read_input_image(&resolved)?;
                    encoded_urls.push(file_to_data_url(&bytes, mime));
                }
                encoded_urls.extend(remote_image_urls);
                if use_openai_edit_schema {
                    body["images"] = Value::Array(
                        encoded_urls
                            .into_iter()
                            .map(|u| json!({ "image_url": u }))
                            .collect(),
                    );
                } else if encoded_urls.len() == 1 {
                    body["image"] = json!({ "url": encoded_urls[0] });
                } else {
                    body["images"] = Value::Array(
                        encoded_urls
                            .into_iter()
                            .map(|u| json!({ "url": u }))
                            .collect(),
                    );
                }
            }
            let effective_mask_url = if let Some(mask_str) = mask_local_path.as_deref() {
                let resolved = resolve_local_path_ref(mask_str)?;
                let (bytes, _name, mime) = read_input_image(&resolved)?;
                Some(file_to_data_url(&bytes, mime))
            } else {
                mask_remote_url
            };
            if let Some(mask_url) = effective_mask_url {
                if use_openai_edit_schema {
                    body["mask"] = json!({ "image_url": mask_url });
                } else {
                    body["mask"] = json!({ "url": mask_url });
                }
            }
            merge_extra_params(&mut body, extra_params);

            let req = attach_mcp_headers(
                self.client_for(&url)
                    .post(&url)
                    .bearer_auth(api_key)
                    .json(&body)
                    .timeout(Duration::from_secs(180)),
                &url,
                &creds.gateway_base_url,
                tool_name,
                &operation,
            );
            req.send().map_err(|e| MediaCallError::Uncertain {
                status: None,
                request_id: None,
                legacy: format!("Image request failed: {e}"),
            })?
        };

        self.handle_media_response(
            creds,
            api_key,
            resp,
            tool_name,
            "Image generation",
            Some(model),
            &model.model,
            "image",
            Some(&operation),
            None,
            None,
            estimated_cny,
            model.wallet_only,
            catalog.pricing_note.as_deref(),
            output_path.as_deref(),
            output_dir.as_deref(),
            default_prefix,
            None,
            wait,
            None,
            None,
        )
    }

    pub fn generate_video(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result = self.generate_video_inner(&creds, &api_key, args);
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    fn generate_video_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        args: &Value,
    ) -> Result<Value, MediaCallError> {
        let prompt = opt_string(args, "prompt");
        let requested_model = opt_string(args, "model");
        let requested_resolution = opt_string(args, "resolution");
        let requested_duration = match opt_u64(args, "duration")? {
            Some(d) => Some(d),
            None => opt_u64(args, "seconds")?,
        };
        let aspect_ratio = opt_string(args, "aspect_ratio");
        let mut image_path = opt_string(args, "image_path");
        let mut image_url = opt_string(args, "image_url");
        let mut end_image_path = opt_string(args, "end_image_path");
        let mut end_image_url = opt_string(args, "end_image_url");
        let mut reference_image_paths = opt_string_array(args, "reference_image_paths")?;
        let mut reference_image_urls = opt_string_array(args, "reference_image_urls")?;
        let mut video_path = opt_string(args, "video_path");
        let mut video_url = opt_string(args, "video_url");
        if let Some(img) = opt_string(args, "image") {
            assign_media_ref(img, &mut image_path, &mut image_url, "image")?;
        }
        if let Some(end_img) = opt_string(args, "end_image") {
            assign_media_ref(end_img, &mut end_image_path, &mut end_image_url, "end_image")?;
        }
        for entry in opt_string_array(args, "reference_images")? {
            push_media_ref(entry, &mut reference_image_paths, &mut reference_image_urls);
        }
        if let Some(vid) = opt_string(args, "video") {
            assign_media_ref(vid, &mut video_path, &mut video_url, "video")?;
        }
        let generate_audio = opt_bool(args, "generate_audio");
        let output_path = opt_string(args, "output_path");
        let output_dir = opt_string(args, "output_dir");
        let wait = opt_bool(args, "wait").unwrap_or(true);
        let extra_params = opt_object(args, "extra_params")?;

        if image_path.is_some() && image_url.is_some() {
            return Err("Provide either 'image_path' or 'image_url', not both.".to_string().into());
        }
        if end_image_path.is_some() && end_image_url.is_some() {
            return Err(
                "Provide either 'end_image_path' or 'end_image_url', not both."
                    .to_string()
                    .into(),
            );
        }
        if video_path.is_some() && video_url.is_some() {
            return Err("Provide either 'video_path' or 'video_url', not both.".to_string().into());
        }
        let total_ref_images = reference_image_paths.len() + reference_image_urls.len();
        if total_ref_images > MAX_REFERENCE_IMAGES {
            return Err(format!(
                "Too many reference images ({total_ref_images}): at most {MAX_REFERENCE_IMAGES} are supported."
            )
            .into());
        }

        let has_video_input = video_path.is_some() || video_url.is_some();
        let has_end_image = end_image_path.is_some() || end_image_url.is_some();
        let has_any_image =
            image_path.is_some() || image_url.is_some() || total_ref_images > 0;

        let operation = opt_string(args, "operation")
            .map(|op| normalize_video_operation(&op))
            .unwrap_or_else(|| {
                if has_video_input {
                    "video_to_video".to_string()
                } else if has_end_image {
                    "first_last_frame_to_video".to_string()
                } else if has_any_image {
                    "image_to_video".to_string()
                } else {
                    "text_to_video".to_string()
                }
            });
        let op_lower = operation.to_ascii_lowercase();

        let prompt_optional_op = matches!(
            op_lower.as_str(),
            "video_extend" | "video_upscale" | "video_interpolate" | "video_translate"
        );
        if !prompt_optional_op && prompt.as_deref().is_none() {
            return Err("Missing or empty required string argument 'prompt'.".to_string().into());
        }
        if matches!(
            op_lower.as_str(),
            "video_to_video"
                | "video_extend"
                | "video_upscale"
                | "video_interpolate"
                | "video_translate"
        ) && !has_video_input
        {
            return Err(format!(
                "Operation '{operation}' requires an input video via 'video', 'video_path', or 'video_url'."
            )
            .into());
        }

        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        check_policy_for_kind(&catalog, "video")?;

        let model = select_model(
            &catalog,
            Some("video"),
            requested_model.as_deref(),
            Some(&operation),
        )?;

        let resolution = choose_video_resolution(model, requested_resolution.as_deref());
        let is_per_request_unit = matches!(
            model.unit.trim().to_ascii_lowercase().as_str(),
            "per_request" | "per_video" | "per_task"
        );
        let duration = if requested_duration.is_some() || !is_per_request_unit {
            Some(choose_video_duration(model, requested_duration)?)
        } else {
            None
        };
        let estimated_cny = estimate_video_cny(model, &resolution, duration.unwrap_or(1));

        let effective_image_url = if let Some(path_str) = image_path.as_deref() {
            let resolved = resolve_local_path_ref(path_str)?;
            let (bytes, _name, mime) = read_input_image(&resolved)?;
            Some(file_to_data_url(&bytes, mime))
        } else {
            image_url
        };

        let effective_end_image_url = if let Some(path_str) = end_image_path.as_deref() {
            let resolved = resolve_local_path_ref(path_str)?;
            let (bytes, _name, mime) = read_input_image(&resolved)?;
            Some(file_to_data_url(&bytes, mime))
        } else {
            end_image_url
        };

        let mut encoded_ref_urls = Vec::with_capacity(total_ref_images);
        for path_str in &reference_image_paths {
            let resolved = resolve_local_path_ref(path_str)?;
            let (bytes, _name, mime) = read_input_image(&resolved)?;
            encoded_ref_urls.push(file_to_data_url(&bytes, mime));
        }
        encoded_ref_urls.extend(reference_image_urls);

        let effective_video_url = if let Some(path_str) = video_path.as_deref() {
            let resolved = resolve_local_path_ref(path_str)?;
            let (bytes, _name, mime) = read_input_video(&resolved)?;
            Some(file_to_data_url(&bytes, mime))
        } else {
            video_url
        };

        let fallback_ep = match op_lower.as_str() {
            "video_to_video" => "/v1/videos/edits",
            "video_extend" => "/v1/videos/extensions",
            "video_upscale" => "/v1/videos/upscale",
            "video_interpolate" => "/v1/videos/interpolate",
            "video_translate" => "/v1/videos/translate",
            _ => "/v1/videos/generations",
        };
        let gen_endpoint = model.resolve_endpoint(Some(&operation), fallback_ep)?;
        let gen_url = join_url(&creds.gateway_base_url, &gen_endpoint);

        let mut body = json!({
            "model": model.model,
            "resolution": resolution,
        });
        if let Some(p) = prompt.as_deref() {
            body["prompt"] = Value::String(p.to_string());
        }
        if let Some(d) = duration {
            body["duration"] = json!(d);
        }
        if let Some(ar) = aspect_ratio {
            body["aspect_ratio"] = Value::String(ar);
        }
        if let Some(ga) = generate_audio {
            body["generate_audio"] = Value::Bool(ga);
        }
        // Aligned with token2api grok_media.go (`image: {url}`, `end_image: {url}`, `reference_images: [{url}]`, `video: {url}`).
        if let Some(img) = effective_image_url {
            body["image"] = json!({ "url": img });
        }
        if let Some(end_img) = effective_end_image_url {
            body["end_image"] = json!({ "url": end_img });
        }
        if !encoded_ref_urls.is_empty() {
            body["reference_images"] = Value::Array(
                encoded_ref_urls
                    .into_iter()
                    .map(|u| json!({ "url": u }))
                    .collect(),
            );
        }
        if let Some(vid) = effective_video_url {
            body["video"] = json!({ "url": vid });
        }
        merge_extra_params(&mut body, extra_params);

        let resp = attach_mcp_headers(
            self.client_for(&gen_url)
                .post(&gen_url)
                .bearer_auth(api_key)
                .json(&body)
                .timeout(Duration::from_secs(120)),
            &gen_url,
            &creds.gateway_base_url,
            "generate_video",
            &operation,
        )
        .send()
        .map_err(|e| MediaCallError::Uncertain {
            status: None,
            request_id: None,
            legacy: format!("Video generation submit failed: {e}"),
        })?;

        self.handle_media_response(
            creds,
            api_key,
            resp,
            "generate_video",
            "Video generation submit",
            Some(model),
            &model.model,
            "video",
            Some(&operation),
            Some(&resolution),
            duration,
            estimated_cny,
            model.wallet_only,
            catalog.pricing_note.as_deref(),
            output_path.as_deref(),
            output_dir.as_deref(),
            "tm-video",
            Some("mp4"),
            wait,
            None,
            None,
        )
    }

    pub fn generate_audio(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result = self.generate_audio_inner(&creds, &api_key, args);
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    fn generate_audio_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        args: &Value,
    ) -> Result<Value, MediaCallError> {
        let text = opt_string(args, "text").or_else(|| opt_string(args, "input"));
        let prompt = opt_string(args, "prompt");
        let text_input = text
            .as_deref()
            .or(prompt.as_deref())
            .ok_or_else(|| "Provide at least one of 'text', 'input', or 'prompt'.".to_string())?
            .to_string();
        let requested_model = opt_string(args, "model");
        let operation = opt_string(args, "operation")
            .map(|op| normalize_audio_operation(&op))
            .unwrap_or_else(|| "text_to_speech".to_string());
        let op_lower = operation.to_ascii_lowercase();
        let voice = opt_string(args, "voice");
        let speed = opt_f64(args, "speed")?;
        let response_format = opt_string(args, "response_format")
            .or_else(|| opt_string(args, "output_format"))
            .or_else(|| opt_string(args, "format"));
        let output_path = opt_string(args, "output_path");
        let output_dir = opt_string(args, "output_dir");
        let wait = opt_bool(args, "wait").unwrap_or(true);
        let extra_params = opt_object(args, "extra_params")?;

        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        check_policy_for_kind(&catalog, "audio")?;

        let model = select_model(
            &catalog,
            Some("audio"),
            requested_model.as_deref(),
            Some(&operation),
        )?;

        let fallback_ep = if op_lower == "text_to_audio" {
            "/v1/audio/generations"
        } else {
            "/v1/audio/speech"
        };
        let endpoint = model.resolve_endpoint(Some(&operation), fallback_ep)?;
        let url = join_url(&creds.gateway_base_url, &endpoint);

        let extra_tier = extra_params
            .and_then(|m| m.get("tier"))
            .and_then(Value::as_str);
        let extra_duration = extra_params
            .and_then(|m| m.get("duration"))
            .and_then(Value::as_u64);
        let estimated_cny = estimate_audio_cny_with_duration(
            model,
            text_input.chars().count(),
            extra_tier.or(response_format.as_deref()),
            extra_duration,
        );

        let mut body = json!({
            "model": model.model,
        });
        if op_lower == "text_to_audio" {
            body["prompt"] = Value::String(text_input.clone());
            if let Some(t) = text.as_deref() {
                body["input"] = Value::String(t.to_string());
            }
        } else {
            body["input"] = Value::String(text_input.clone());
            if let Some(p) = prompt.as_deref()
                && text.is_some()
            {
                body["prompt"] = Value::String(p.to_string());
            }
        }
        if let Some(v) = voice {
            body["voice"] = Value::String(v);
        }
        if let Some(sp) = speed {
            body["speed"] = json!(sp);
        }
        if let Some(fmt) = response_format.as_deref() {
            body["response_format"] = Value::String(fmt.to_string());
        }
        merge_extra_params(&mut body, extra_params);

        let resp = attach_mcp_headers(
            self.client_for(&url)
                .post(&url)
                .bearer_auth(api_key)
                .json(&body)
                .timeout(Duration::from_secs(180)),
            &url,
            &creds.gateway_base_url,
            "generate_audio",
            &operation,
        )
        .send()
        .map_err(|e| MediaCallError::Uncertain {
            status: None,
            request_id: None,
            legacy: format!("Audio generation request failed: {e}"),
        })?;

        self.handle_media_response(
            creds,
            api_key,
            resp,
            "generate_audio",
            "Audio generation",
            Some(model),
            &model.model,
            "audio",
            Some(&operation),
            None,
            extra_duration,
            estimated_cny,
            model.wallet_only,
            catalog.pricing_note.as_deref(),
            output_path.as_deref(),
            output_dir.as_deref(),
            "tm-audio",
            response_format.as_deref(),
            wait,
            None,
            None,
        )
    }

    pub fn generate_3d(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result = self.generate_3d_inner(&creds, &api_key, args);
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    fn generate_3d_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        args: &Value,
    ) -> Result<Value, MediaCallError> {
        let prompt = opt_string(args, "prompt");
        let requested_model = opt_string(args, "model");
        let tier = opt_string(args, "tier");
        let format = opt_string(args, "format").or_else(|| opt_string(args, "output_format"));
        let output_path = opt_string(args, "output_path");
        let output_dir = opt_string(args, "output_dir");
        let wait = opt_bool(args, "wait").unwrap_or(true);
        let extra_params = opt_object(args, "extra_params")?;

        let mut local_image_paths = Vec::new();
        if let Some(p) = opt_string(args, "image_path") {
            local_image_paths.push(p);
        }
        local_image_paths.extend(opt_string_array(args, "image_paths")?);

        let mut remote_image_urls = Vec::new();
        if let Some(u) = opt_string(args, "image_url") {
            remote_image_urls.push(u);
        }
        remote_image_urls.extend(opt_string_array(args, "image_urls")?);
        for entry in opt_string_or_array(args, "image")? {
            push_media_ref(entry, &mut local_image_paths, &mut remote_image_urls);
        }
        for entry in opt_string_or_array(args, "images")? {
            push_media_ref(entry, &mut local_image_paths, &mut remote_image_urls);
        }

        let total_images = local_image_paths.len() + remote_image_urls.len();
        if total_images > MAX_REFERENCE_IMAGES {
            return Err(format!(
                "Too many input images ({total_images}): at most {MAX_REFERENCE_IMAGES} images are supported."
            )
            .into());
        }

        let operation = opt_string(args, "operation").unwrap_or_else(|| {
            if total_images > 0 {
                "image_to_3d".to_string()
            } else {
                "text_to_3d".to_string()
            }
        });
        let op_lower = operation.to_ascii_lowercase();

        if op_lower == "text_to_3d" && prompt.as_deref().is_none() {
            return Err(
                "Missing or empty required string argument 'prompt' for text_to_3d."
                    .to_string()
                    .into(),
            );
        }
        if op_lower == "image_to_3d" && total_images == 0 {
            return Err("Operation 'image_to_3d' requires at least one input image via 'image', 'images', 'image_path', or 'image_url'.".to_string().into());
        }

        let catalog = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)?;
        check_policy_for_kind(&catalog, "3d")?;

        let model = select_model(
            &catalog,
            Some("3d"),
            requested_model.as_deref(),
            Some(&operation),
        )?;

        let endpoint = model.resolve_endpoint(Some(&operation), "/v1/3d/generations")?;
        let url = join_url(&creds.gateway_base_url, &endpoint);
        let estimated_cny = estimate_3d_cny(model, tier.as_deref());

        let mut body = json!({
            "model": model.model,
        });
        if let Some(p) = prompt.as_deref() {
            body["prompt"] = Value::String(p.to_string());
        }
        if let Some(t) = tier.as_deref() {
            body["tier"] = Value::String(t.to_string());
        }
        if let Some(f) = format.as_deref() {
            body["format"] = Value::String(f.to_string());
        }
        if total_images > 0 {
            let mut encoded_urls = Vec::with_capacity(total_images);
            for path_str in &local_image_paths {
                let resolved = resolve_local_path_ref(path_str)?;
                let (bytes, _name, mime) = read_input_image(&resolved)?;
                encoded_urls.push(file_to_data_url(&bytes, mime));
            }
            encoded_urls.extend(remote_image_urls);
            if encoded_urls.len() == 1 {
                body["image"] = json!({ "url": encoded_urls[0] });
            } else {
                body["images"] = Value::Array(
                    encoded_urls
                        .into_iter()
                        .map(|u| json!({ "url": u }))
                        .collect(),
                );
            }
        }
        merge_extra_params(&mut body, extra_params);

        let resp = attach_mcp_headers(
            self.client_for(&url)
                .post(&url)
                .bearer_auth(api_key)
                .json(&body)
                .timeout(Duration::from_secs(120)),
            &url,
            &creds.gateway_base_url,
            "generate_3d",
            &operation,
        )
        .send()
        .map_err(|e| MediaCallError::Uncertain {
            status: None,
            request_id: None,
            legacy: format!("3D generation request failed: {e}"),
        })?;

        self.handle_media_response(
            creds,
            api_key,
            resp,
            "generate_3d",
            "3D generation",
            Some(model),
            &model.model,
            "3d",
            Some(&operation),
            None,
            None,
            estimated_cny,
            model.wallet_only,
            catalog.pricing_note.as_deref(),
            output_path.as_deref(),
            output_dir.as_deref(),
            "tm-3d",
            format.as_deref(),
            wait,
            None,
            None,
        )
    }

    pub fn get_media_task(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result = self.get_media_task_inner(&creds, &api_key, args, "get_media_task", None);
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    pub fn get_video_task(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result =
            self.get_media_task_inner(&creds, &api_key, args, "get_video_task", Some("video"));
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    fn get_media_task_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        args: &Value,
        tool_name: &str,
        forced_kind: Option<&str>,
    ) -> Result<Value, MediaCallError> {
        let request_id = req_non_empty_string(args, "request_id")?;
        let requested_model = opt_string(args, "model");
        let explicit_kind = forced_kind
            .map(str::to_string)
            .or_else(|| opt_string(args, "kind"));
        let status_override = opt_string(args, "status_endpoint")
            .map(|s| validate_relative_endpoint(&s))
            .transpose()?;
        let content_override = opt_string(args, "content_endpoint")
            .map(|s| validate_relative_endpoint(&s))
            .transpose()?;
        let output_path = opt_string(args, "output_path");
        let output_dir = opt_string(args, "output_dir");
        let wait = opt_bool(args, "wait").unwrap_or(false);

        let catalog_opt = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false)
            .ok();
        let model_opt = catalog_opt.as_ref().and_then(|cat| {
            if let Some(req) = requested_model.as_deref() {
                select_model(cat, explicit_kind.as_deref(), Some(req), None)
                    .ok()
                    .or_else(|| select_model(cat, None, Some(req), None).ok())
            } else if let Some(k) = explicit_kind.as_deref() {
                select_model(cat, Some(k), None, None).ok()
            } else {
                None
            }
        });

        let kind = explicit_kind
            .or_else(|| model_opt.map(|m| m.kind.clone()))
            .unwrap_or_else(|| "video".to_string());
        let model_name = model_opt
            .map(|m| m.model.as_str())
            .or(requested_model.as_deref())
            .unwrap_or(kind.as_str());

        let status_tmpl = resolve_status_template(status_override.as_deref(), model_opt, &kind)?;
        let content_tmpl =
            resolve_content_template(content_override.as_deref(), model_opt, &kind)?;
        let prefix = default_prefix_for_kind(&kind);

        let ctx = TaskPollContext {
            tool_name,
            request_id: &request_id,
            model_name,
            kind: &kind,
            operation: None,
            status_template: &status_tmpl,
            content_template: content_tmpl.as_deref(),
            resolution: None,
            duration: None,
            estimated_cny: None,
            wallet_only: model_opt.is_some_and(|m| m.wallet_only),
            pricing_note: catalog_opt.as_ref().and_then(|c| c.pricing_note.as_deref()),
            output_path: output_path.as_deref(),
            output_dir: output_dir.as_deref(),
            default_prefix: prefix,
            format_hint: None,
            wait,
        };
        self.poll_and_download_media_task(creds, api_key, &ctx)
    }

    pub fn invoke_media_model(&self, args: &Value) -> Result<Value, String> {
        let creds = media_credentials(self.host);
        let api_key = creds.api_key_required()?.to_string();
        let result = self.invoke_media_model_inner(&creds, &api_key, args);
        result.map_err(|e| redact_secret(&e.legacy_message(), &api_key))
    }

    fn invoke_media_model_inner(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        args: &Value,
    ) -> Result<Value, MediaCallError> {
        let requested_model = req_non_empty_string(args, "model")?;
        if crate::catalog::reserved_model(&requested_model) {
            return Err("模型未上架或目录不可用。".to_string().into());
        }
        let operation = opt_string(args, "operation");
        // Validate explicit relative endpoints upfront before any network call.
        let explicit_endpoint = opt_string(args, "endpoint")
            .map(|e| validate_relative_endpoint(&e))
            .transpose()?;
        let status_override = opt_string(args, "status_endpoint")
            .map(|e| validate_relative_endpoint(&e))
            .transpose()?;
        let content_override = opt_string(args, "content_endpoint")
            .map(|e| validate_relative_endpoint(&e))
            .transpose()?;
        let payload_obj = opt_object(args, "payload")?;
        let local_files_obj = opt_object(args, "local_files")?;
        let output_path = opt_string(args, "output_path");
        let output_dir = opt_string(args, "output_dir");
        let wait = opt_bool(args, "wait").unwrap_or(true);

        let catalog_res = self
            .catalog_cache
            .get_or_fetch(&|u| self.client_for(u), creds, false);
        let catalog_opt = catalog_res.as_ref().ok();
        let model_opt = catalog_opt.and_then(|cat| {
            select_model(cat, None, Some(&requested_model), operation.as_deref()).ok()
        });

        if let (Some(cat), Some(m)) = (catalog_opt, model_opt) {
            check_policy_for_kind(cat, &m.kind)?;
        }

        let resolved_endpoint = if let Some(ep) = explicit_endpoint {
            ep
        } else if let Some(m) = model_opt {
            let fallback = default_generate_endpoint_for_kind(&m.kind);
            m.resolve_endpoint(operation.as_deref(), fallback)?
        } else if let Err(cat_err) = &catalog_res {
            return Err(format!(
                "Cannot resolve endpoint for model '{requested_model}' without explicit 'endpoint': {cat_err}"
            )
            .into());
        } else {
            return Err(format!(
                "Model '{requested_model}' was not found in the enabled catalog. Pass an explicit gateway-relative 'endpoint' starting with '/' or choose a model from list_media_models."
            )
            .into());
        };

        let model_name = model_opt
            .map(|m| m.model.as_str())
            .unwrap_or(&requested_model);
        let kind = model_opt
            .map(|m| m.kind.as_str())
            .unwrap_or("media");

        let mut body = match payload_obj {
            Some(map) => Value::Object(map.clone()),
            None => json!({}),
        };
        if let Some(obj) = body.as_object_mut()
            && !obj.contains_key("model")
        {
            obj.insert("model".to_string(), Value::String(model_name.to_string()));
        }

        if let Some(files_map) = local_files_obj {
            for (field, val) in files_map {
                let path_str = val
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("local_files['{field}'] must be a non-empty local file path string.")
                    })?;
                let resolved = resolve_local_path_ref(path_str)?;
                let (bytes, _name, mime) = read_local_media_file(&resolved)?;
                let data_url = file_to_data_url(&bytes, mime);
                set_dot_path(&mut body, field, Value::String(data_url))?;
            }
        }

        let url = join_url(&creds.gateway_base_url, &resolved_endpoint);
        let invoke_op = operation.as_deref().unwrap_or("invoke");
        let resp = attach_mcp_headers(
            self.client_for(&url)
                .post(&url)
                .bearer_auth(api_key)
                .json(&body)
                .timeout(Duration::from_secs(180)),
            &url,
            &creds.gateway_base_url,
            "invoke_media_model",
            invoke_op,
        )
        .send()
        .map_err(|e| MediaCallError::Uncertain {
            status: None,
            request_id: None,
            legacy: format!("Media model invocation failed: {e}"),
        })?;

        let format_hint = body
            .get("response_format")
            .or_else(|| body.get("format"))
            .and_then(Value::as_str);

        self.handle_media_response(
            creds,
            api_key,
            resp,
            "invoke_media_model",
            "Media invocation",
            model_opt,
            model_name,
            kind,
            operation.as_deref(),
            None,
            None,
            None,
            model_opt.is_some_and(|m| m.wallet_only),
            catalog_opt.and_then(|c| c.pricing_note.as_deref()),
            output_path.as_deref(),
            output_dir.as_deref(),
            default_prefix_for_kind(kind),
            format_hint,
            wait,
            status_override.as_deref(),
            content_override.as_deref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_media_response(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        resp: reqwest::blocking::Response,
        tool_name: &str,
        action: &str,
        model_opt: Option<&MediaModelItem>,
        model_name: &str,
        kind: &str,
        operation: Option<&str>,
        resolution: Option<&str>,
        duration: Option<u64>,
        estimated_cny: Option<f64>,
        wallet_only: bool,
        pricing_note: Option<&str>,
        output_path: Option<&str>,
        output_dir: Option<&str>,
        default_prefix: &str,
        format_hint: Option<&str>,
        wait: bool,
        status_override: Option<&str>,
        content_override: Option<&str>,
    ) -> Result<Value, MediaCallError> {
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = resp
            .bytes()
            .map_err(|e| MediaCallError::Uncertain {
                status: Some(status.as_u16()),
                request_id: None,
                legacy: format!("{action} failed reading response body: {e}"),
            })?
            .to_vec();

        if !status.is_success() {
            let code = status.as_u16();
            let detail = summarize_http_error(code, &bytes, api_key);
            let legacy = format!("{action} failed: {detail}");
            if is_definite_rejection_status(code) {
                return Err(MediaCallError::HttpRejected {
                    status: code,
                    detail: extract_json_error_detail(&bytes),
                    legacy,
                });
            }
            return Err(MediaCallError::Uncertain {
                status: Some(code),
                request_id: None,
                legacy,
            });
        }

        // 1. Direct binary response (e.g. TTS audio stream, raw image/3D/video bytes)
        if !is_json_envelope(content_type.as_deref(), &bytes) {
            if bytes.is_empty() {
                return Err(MediaCallError::Uncertain {
                    status: Some(status.as_u16()),
                    request_id: None,
                    legacy: format!("{action} returned an empty binary body."),
                });
            }
            let (ext, mime_type) = detect_media_format(
                &bytes,
                content_type.as_deref(),
                None,
                Some(kind),
                format_hint,
            );
            let dest = resolve_output_path_in(output_path, output_dir, default_prefix, ext)?;
            write_atomic(&dest, &bytes)?;
            let dest_str = dest.to_string_lossy().to_string();
            let mut out = json!({
                "status": "done",
                "model": model_name,
                "kind": kind,
                "operation": operation,
                "resolution": resolution,
                "duration": duration,
                "output_path": dest_str,
                "output_paths": [dest_str],
                "bytes": bytes.len(),
                "mime_type": mime_type,
                "detected_extension": ext,
                "estimated_cny": estimated_cny,
                "wallet_only": wallet_only,
                "pricing_note": pricing_note,
            });
            attach_display_metadata(&mut out, kind, &dest);
            return Ok(out);
        }

        let resp_json: Value = serde_json::from_slice(&bytes).map_err(|e| MediaCallError::Uncertain {
            status: Some(status.as_u16()),
            request_id: None,
            legacy: format!("{action} returned invalid JSON: {e}"),
        })?;

        // 2. Immediate media payload(s) in JSON (`data[*].b64_json`, `data[*].url`, inline base64, or direct media URL)
        let items = self
            .extract_immediate_media_items(
                &resp_json,
                &creds.gateway_base_url,
                api_key,
                tool_name,
                kind,
            )
            .map_err(|e| MediaCallError::Uncertain {
                status: Some(status.as_u16()),
                request_id: extract_request_id(&resp_json),
                legacy: e,
            })?;
        if !items.is_empty() {
            let batch_ms = now_epoch_millis();
            let total = items.len();
            let mut saved_paths = Vec::with_capacity(total);
            let mut first_bytes = 0usize;
            let mut first_mime = "";
            let mut first_ext = "";
            for (idx, item) in items.iter().enumerate() {
                let (ext, mime_type) = detect_media_format(
                    &item.bytes,
                    item.content_type.as_deref(),
                    item.source_url.as_deref(),
                    Some(kind),
                    format_hint,
                );
                let dest = resolve_multi_output_path_in(
                    output_path,
                    output_dir,
                    default_prefix,
                    ext,
                    idx,
                    total,
                    batch_ms,
                )?;
                write_atomic(&dest, &item.bytes)?;
                if idx == 0 {
                    first_bytes = item.bytes.len();
                    first_mime = mime_type;
                    first_ext = ext;
                }
                saved_paths.push(dest.to_string_lossy().to_string());
            }

            let mut out = json!({
                "status": "done",
                "model": model_name,
                "kind": kind,
                "operation": operation,
                "resolution": resolution,
                "duration": duration,
                "output_path": saved_paths[0],
                "output_paths": saved_paths,
                "bytes": first_bytes,
                "mime_type": first_mime,
                "detected_extension": first_ext,
                "estimated_cny": estimated_cny,
                "wallet_only": wallet_only,
                "pricing_note": pricing_note,
            });
            attach_display_metadata(&mut out, kind, Path::new(&saved_paths[0]));
            if let Some(req_id) = extract_request_id(&resp_json) {
                out["request_id"] = Value::String(req_id);
            }
            return Ok(out);
        }

        // 3. Asynchronous task (`request_id` / `task_id` / `id`)
        if let Some(request_id) = extract_request_id(&resp_json) {
            if !wait {
                return Ok(pending_task_response(
                    &request_id,
                    model_name,
                    kind,
                    operation,
                    resolution,
                    duration,
                    estimated_cny,
                    wallet_only,
                    pricing_note,
                    &pending_submit_hint(kind),
                ));
            }
            let status_tmpl = resolve_status_template(status_override, model_opt, kind)?;
            let content_tmpl = resolve_content_template(content_override, model_opt, kind)?;
            let ctx = TaskPollContext {
                tool_name,
                request_id: &request_id,
                model_name,
                kind,
                operation,
                status_template: &status_tmpl,
                content_template: content_tmpl.as_deref(),
                resolution,
                duration,
                estimated_cny,
                wallet_only,
                pricing_note,
                output_path,
                output_dir,
                default_prefix,
                format_hint,
                wait: true,
            };
            return self.poll_and_download_media_task(creds, api_key, &ctx);
        }

        // 4. Generic pass-through JSON for future non-binary invoke_media_model responses
        if action == "Media invocation" {
            return Ok(json!({
                "status": "ok",
                "model": model_name,
                "kind": kind,
                "operation": operation,
                "response": resp_json,
            }));
        }

        Err(MediaCallError::Uncertain {
            status: Some(status.as_u16()),
            request_id: None,
            legacy: format!(
                "{action} response contained neither downloadable media data nor an async request_id / task_id."
            ),
        })
    }

    fn poll_and_download_media_task(
        &self,
        creds: &ResolvedCredentials,
        api_key: &str,
        ctx: &TaskPollContext<'_>,
    ) -> Result<Value, MediaCallError> {
        let encoded_id = encode_path_segment(ctx.request_id);
        let status_path = ctx.status_template.replace("{request_id}", &encoded_id);
        let status_url = join_url(&creds.gateway_base_url, &status_path);

        let explicit_content_url = ctx.content_template.map(|tmpl| {
            let p = tmpl.replace("{request_id}", &encoded_id);
            join_url(&creds.gateway_base_url, &p)
        });
        let derived_content_url = format!("{}/content", status_url.trim_end_matches('/'));

        let poll_interval = poll_interval_from_env();
        let max_wait = max_wait_from_env();
        let started = Instant::now();

        loop {
            let resp = attach_mcp_headers(
                self.client_for(&status_url)
                    .get(&status_url)
                    .bearer_auth(api_key)
                    .timeout(Duration::from_secs(60)),
                &status_url,
                &creds.gateway_base_url,
                ctx.tool_name,
                "poll",
            )
            .send()
            .map_err(|e| MediaCallError::Uncertain {
                status: None,
                request_id: Some(ctx.request_id.to_string()),
                legacy: format!(
                    "Media task status check failed for request_id '{}': {e}",
                    ctx.request_id
                ),
            })?;
            let status_json =
                parse_json_response(resp, "Media task status check", api_key).map_err(|e| {
                    MediaCallError::Uncertain {
                        status: None,
                        request_id: Some(ctx.request_id.to_string()),
                        legacy: e,
                    }
                })?;
            let status_raw = extract_status(&status_json).unwrap_or_else(|| "pending".to_string());
            let status_lower = status_raw.to_ascii_lowercase();

            if is_task_success(&status_lower) {
                let fallback_media_url = extract_media_url(&status_json);
                let inline_b64 = extract_inline_base64(&status_json);
                let downloaded = self
                    .download_task_result(
                        explicit_content_url.as_deref(),
                        &derived_content_url,
                        fallback_media_url.as_deref(),
                        inline_b64.as_deref(),
                        &creds.gateway_base_url,
                        api_key,
                        ctx.tool_name,
                        ctx.kind,
                    )
                    .map_err(|e| MediaCallError::Uncertain {
                        status: None,
                        request_id: Some(ctx.request_id.to_string()),
                        legacy: e,
                    })?;
                let (ext, mime_type) = detect_media_format(
                    &downloaded.bytes,
                    downloaded.content_type.as_deref(),
                    downloaded.source_url.as_deref(),
                    Some(ctx.kind),
                    ctx.format_hint,
                );
                let dest = resolve_output_path_in(
                    ctx.output_path,
                    ctx.output_dir,
                    ctx.default_prefix,
                    ext,
                )?;
                write_atomic(&dest, &downloaded.bytes)?;
                let dest_str = dest.to_string_lossy().to_string();

                let mut out = json!({
                    "status": "done",
                    "request_id": ctx.request_id,
                    "model": ctx.model_name,
                    "kind": ctx.kind,
                    "operation": ctx.operation,
                    "resolution": ctx.resolution,
                    "duration": ctx.duration,
                    "output_path": dest_str,
                    "output_paths": [dest_str],
                    "bytes": downloaded.bytes.len(),
                    "mime_type": mime_type,
                    "detected_extension": ext,
                    "estimated_cny": ctx.estimated_cny,
                    "wallet_only": ctx.wallet_only,
                    "pricing_note": ctx.pricing_note,
                });
                attach_display_metadata(&mut out, ctx.kind, &dest);
                return Ok(out);
            }

            if is_task_failure(&status_lower) {
                let detail = extract_error_message(&status_json)
                    .unwrap_or_else(|| format!("Task ended with status '{status_raw}'"));
                return Err(MediaCallError::TaskFailed {
                    request_id: ctx.request_id.to_string(),
                    detail: detail.clone(),
                    legacy: format!(
                        "Media task '{}' failed ({status_raw}): {detail}",
                        ctx.request_id
                    ),
                });
            }

            if !ctx.wait {
                return Ok(pending_task_response(
                    ctx.request_id,
                    ctx.model_name,
                    ctx.kind,
                    ctx.operation,
                    ctx.resolution,
                    ctx.duration,
                    ctx.estimated_cny,
                    ctx.wallet_only,
                    ctx.pricing_note,
                    &format!(
                        "Media job is still '{status_raw}'. Call get_media_task with request_id '{}' later to retrieve the output.",
                        ctx.request_id
                    ),
                ));
            }

            if started.elapsed() >= max_wait {
                return Ok(pending_task_response(
                    ctx.request_id,
                    ctx.model_name,
                    ctx.kind,
                    ctx.operation,
                    ctx.resolution,
                    ctx.duration,
                    ctx.estimated_cny,
                    ctx.wallet_only,
                    ctx.pricing_note,
                    &format!(
                        "Timed out waiting after {}s while job status is '{status_raw}'. The job is still running — call get_media_task with request_id '{}' later to download the output.",
                        max_wait.as_secs(),
                        ctx.request_id
                    ),
                ));
            }

            let remaining = max_wait.saturating_sub(started.elapsed());
            std::thread::sleep(poll_interval.min(remaining));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn download_task_result(
        &self,
        explicit_content_url: Option<&str>,
        derived_content_url: &str,
        fallback_media_url: Option<&str>,
        inline_b64: Option<&str>,
        gateway_base_url: &str,
        api_key: &str,
        tool_name: &str,
        label: &str,
    ) -> Result<DownloadedBytes, String> {
        // When an explicit content endpoint is declared (e.g. /v1/videos/{request_id}/content),
        // prefer it first and fall back to status response URL / inline base64.
        if let Some(content_url) = explicit_content_url {
            match self.fetch_content_endpoint(
                content_url,
                gateway_base_url,
                api_key,
                tool_name,
                label,
            ) {
                Ok(d) => return Ok(d),
                Err(primary_err) => {
                    if let Some(url) = fallback_media_url {
                        return self
                            .download_url_with_meta(
                                url,
                                gateway_base_url,
                                api_key,
                                tool_name,
                                label,
                            )
                            .map_err(|fb| format!("{primary_err}; fallback URL failed: {fb}"));
                    }
                    if let Some(b64) = inline_b64 {
                        return decode_base64_item(b64)
                            .map_err(|fb| format!("{primary_err}; inline base64 decode failed: {fb}"));
                    }
                    return Err(primary_err);
                }
            }
        }

        // No explicit content endpoint: prefer direct URL or inline base64 from the status payload
        // to avoid unnecessary 404s on providers without a /content route.
        if let Some(url) = fallback_media_url {
            return self.download_url_with_meta(url, gateway_base_url, api_key, tool_name, label);
        }
        if let Some(b64) = inline_b64 {
            return decode_base64_item(b64);
        }

        // Final fallback: try derived `{status_url}/content`.
        self.fetch_content_endpoint(
            derived_content_url,
            gateway_base_url,
            api_key,
            tool_name,
            label,
        )
    }

    fn fetch_content_endpoint(
        &self,
        content_url: &str,
        gateway_base_url: &str,
        api_key: &str,
        tool_name: &str,
        label: &str,
    ) -> Result<DownloadedBytes, String> {
        let resp = attach_mcp_headers(
            self.client_for(content_url)
                .get(content_url)
                .bearer_auth(api_key)
                .timeout(Duration::from_secs(180)),
            content_url,
            gateway_base_url,
            tool_name,
            "download",
        )
        .send()
        .map_err(|e| format!("{label} content download failed: {e}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = resp
            .bytes()
            .map_err(|e| format!("Failed reading {label} response body: {e}"))?
            .to_vec();
        if !status.is_success() {
            let msg = summarize_http_error(status.as_u16(), &bytes, api_key);
            return Err(format!("{label} content download failed: {msg}"));
        }
        if is_json_envelope(content_type.as_deref(), &bytes) {
            let parsed: Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("{label} content endpoint returned invalid JSON: {e}"))?;
            if let Some(redirect_url) = extract_media_url(&parsed) {
                return self.download_url_with_meta(
                    &redirect_url,
                    gateway_base_url,
                    api_key,
                    tool_name,
                    label,
                );
            }
            if let Some(b64) = extract_inline_base64(&parsed) {
                return decode_base64_item(&b64);
            }
            return Err(format!(
                "{label} content endpoint returned JSON without a downloadable media URL or base64 payload."
            ));
        }
        if bytes.is_empty() {
            return Err(format!("Downloaded {label} file is empty."));
        }
        Ok(DownloadedBytes {
            bytes,
            content_type,
            source_url: Some(content_url.to_string()),
        })
    }

    fn extract_immediate_media_items(
        &self,
        resp_json: &Value,
        gateway_base_url: &str,
        api_key: &str,
        tool_name: &str,
        label: &str,
    ) -> Result<Vec<DownloadedBytes>, String> {
        let mut results = Vec::new();

        // 1. Standard OpenAI/xAI `data` array (`[{b64_json | url}, ...]`)
        if let Some(arr) = resp_json.get("data").and_then(Value::as_array) {
            for item in arr {
                if let Some(b64) = item
                    .get("b64_json")
                    .or_else(|| item.get("audio_base64"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    results.push(decode_base64_item(b64)?);
                    continue;
                }
                if let Some(url) = item
                    .get("url")
                    .or_else(|| item.get("video_url"))
                    .or_else(|| item.get("audio_url"))
                    .or_else(|| item.get("model_url"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    results.push(self.download_url_with_meta(
                        url,
                        gateway_base_url,
                        api_key,
                        tool_name,
                        label,
                    )?);
                }
            }
            if !results.is_empty() {
                return Ok(results);
            }
        }

        // 2. Top-level / nested inline base64 payload (e.g. TTS JSON `audio_base64` / `b64_json`)
        if let Some(b64) = extract_inline_base64(resp_json) {
            results.push(decode_base64_item(&b64)?);
            return Ok(results);
        }

        // 3. Direct downloadable URL in response (only when status is NOT explicitly pending/queued/running)
        let status_pending = extract_status(resp_json).is_some_and(|s| {
            let sl = s.to_ascii_lowercase();
            matches!(
                sl.as_str(),
                "pending" | "queued" | "processing" | "running" | "in_progress" | "submitted"
            )
        });
        if !status_pending
            && let Some(url) = extract_media_url(resp_json)
        {
            results.push(self.download_url_with_meta(
                &url,
                gateway_base_url,
                api_key,
                tool_name,
                label,
            )?);
            return Ok(results);
        }

        Ok(results)
    }

    fn download_url_with_meta(
        &self,
        raw_url: &str,
        gateway_base_url: &str,
        api_key: &str,
        tool_name: &str,
        label: &str,
    ) -> Result<DownloadedBytes, String> {
        let trimmed = raw_url.trim();
        let url = if trimmed.starts_with('/') {
            let safe = validate_relative_endpoint(trimmed)?;
            join_url(gateway_base_url, &safe)
        } else {
            trimmed.to_string()
        };

        let mut req = self
            .client_for(&url)
            .get(&url)
            .timeout(Duration::from_secs(180));
        // Only attach Bearer auth and X-TM-MCP telemetry headers when downloading from the same origin as the gateway.
        if same_origin(&url, gateway_base_url) {
            req = attach_mcp_headers(
                req.bearer_auth(api_key),
                &url,
                gateway_base_url,
                tool_name,
                "download",
            );
        }
        let resp = req
            .send()
            .map_err(|e| format!("Failed downloading {label} URL: {e}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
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
        Ok(DownloadedBytes {
            bytes,
            content_type,
            source_url: Some(url),
        })
    }
}

fn sanitize_mcp_header_value(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            out.push(c);
        } else if c.is_whitespace() || c == '/' {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    if out.is_empty() {
        fallback.to_string()
    } else {
        out
    }
}

fn attach_mcp_headers(
    req: reqwest::blocking::RequestBuilder,
    url: &str,
    gateway_base_url: &str,
    tool_name: &str,
    op: &str,
) -> reqwest::blocking::RequestBuilder {
    if !same_origin(url, gateway_base_url) {
        return req;
    }
    let mcp_ver = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
    let tool_clean = sanitize_mcp_header_value(tool_name, "unknown");
    let op_clean = sanitize_mcp_header_value(op, "invoke");
    req.header("X-TM-MCP", mcp_ver)
        .header("X-TM-MCP-Tool", tool_clean)
        .header("X-TM-MCP-Op", op_clean)
}

pub(super) fn normalize_image_operation(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "edit" | "edits" | "i2i" | "img2img" | "image_edit" | "image_edits" => {
            "image_to_image".to_string()
        }
        "t2i" | "txt2img" | "generate" | "generation" => "text_to_image".to_string(),
        "upscale" => "image_upscale".to_string(),
        "cutout" => "image_cutout".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn normalize_video_operation(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "t2v" | "txt2vid" | "generate" | "generation" => "text_to_video".to_string(),
        "i2v" | "img2vid" => "image_to_video".to_string(),
        "flf" | "first_last_frame" => "first_last_frame_to_video".to_string(),
        "v2v" | "edit" | "edits" | "video_edit" => "video_to_video".to_string(),
        "extend" => "video_extend".to_string(),
        "upscale" => "video_upscale".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn normalize_audio_operation(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tts" | "speech" | "generate" => "text_to_speech".to_string(),
        "music" | "audio" => "text_to_audio".to_string(),
        other => other.to_string(),
    }
}

fn percent_decode_path(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("无效的 file:// 路径编码。".into());
            }
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            let (Some(hi), Some(lo)) = (hi, lo) else {
                return Err("无效的 file:// 路径编码。".into());
            };
            let decoded = ((hi << 4) | lo) as u8;
            if decoded == 0 {
                return Err("文件路径包含非法空字节。".into());
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "无效的 UTF-8 文件路径。".into())
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

pub(super) fn resolve_local_path_ref(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("本地文件路径无效。".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    let path_str = if lower.starts_with("file://") {
        let rest = &trimmed[7..];
        let path_part = if let Some(after_slash) = rest.strip_prefix('/') {
            // file:///path or file:///C:/path
            let decoded = percent_decode_path(after_slash)?;
            if has_windows_drive_prefix(&decoded) {
                decoded
            } else {
                format!("/{decoded}")
            }
        } else if rest.len() >= 10
            && rest[..9].eq_ignore_ascii_case("localhost")
            && rest.as_bytes()[9] == b'/'
        {
            let after_host = &rest[10..];
            let decoded = percent_decode_path(after_host)?;
            if has_windows_drive_prefix(&decoded) {
                decoded
            } else {
                format!("/{decoded}")
            }
        } else {
            return Err("不支持远程主机或 UNC file:// 路径。".into());
        };
        path_part
    } else if lower.starts_with("file:") {
        let rest = trimmed[5..].trim();
        if rest.is_empty() || rest.starts_with("//") || rest.starts_with(r"\\") {
            return Err("不支持空路径或 UNC 路径。".into());
        }
        rest.to_string()
    } else {
        if trimmed.contains("://") {
            return Err("仅支持 HTTPS 链接、data: URI 或本地文件路径。".into());
        }
        if trimmed.starts_with("//") || trimmed.starts_with(r"\\") {
            return Err("不支持 UNC 网络路径。".into());
        }
        let first_sep = trimmed.find(['/', '\\']).unwrap_or(trimmed.len());
        if let Some(colon) = trimmed[..first_sep].find(':') {
            // Only allow single-letter Windows drive prefix like C:\... or C:/...
            if !(colon == 1 && has_windows_drive_prefix(trimmed)) {
                return Err("不支持该协议或路径格式。".into());
            }
        }
        trimmed.to_string()
    };

    if path_str.starts_with("//") || path_str.starts_with(r"\\") {
        return Err("不支持 UNC 网络路径。".into());
    }

    if path_str == "~" {
        return crate::credentials::current_home_dir().ok_or_else(|| "无法解析用户主目录。".into());
    }
    if let Some(rest) = path_str
        .strip_prefix("~/")
        .or_else(|| path_str.strip_prefix(r"~\"))
    {
        let home = crate::credentials::current_home_dir()
            .ok_or_else(|| "无法解析用户主目录。".to_string())?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(path_str))
}

pub(super) fn sanitize_upstream_detail(raw: &str, api_key: Option<&str>) -> String {
    let mut s = redact_optional_secret(raw, api_key);
    // Strip http:// and https:// URLs so internal/upstream endpoints never leak.
    while let Some(pos) = s.find("https://").or_else(|| s.find("http://")) {
        let tail = &s[pos..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            })
            .unwrap_or(tail.len());
        s.replace_range(pos..pos + end, "[URL]");
    }
    // Redact Bearer tokens and sk- keys defensively.
    let mut tokens: Vec<String> = Vec::new();
    let mut prev_bearer = false;
    for part in s.split_whitespace() {
        let clean = part.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '.' | ')' | '('));
        if prev_bearer && clean.len() >= 6 {
            tokens.push(clean.to_string());
            prev_bearer = false;
            continue;
        }
        prev_bearer = clean.eq_ignore_ascii_case("bearer");
        if clean.starts_with("sk-") && clean.len() >= 10 {
            tokens.push(clean.to_string());
        }
    }
    for tok in tokens {
        s = s.replace(&tok, "[REDACTED]");
    }
    let normalized: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    normalized.chars().take(240).collect()
}

fn is_remote_media_ref(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("data:")
}

fn push_media_ref(val: String, local: &mut Vec<String>, remote: &mut Vec<String>) {
    if is_remote_media_ref(&val) {
        remote.push(val);
    } else {
        local.push(val);
    }
}

fn assign_media_ref(
    val: String,
    local: &mut Option<String>,
    remote: &mut Option<String>,
    field: &str,
) -> Result<(), String> {
    if local.is_some() || remote.is_some() {
        return Err(format!(
            "Do not combine '{field}' with legacy '{field}_path'/'{field}_url'."
        ));
    }
    if is_remote_media_ref(&val) {
        *remote = Some(val);
    } else {
        *local = Some(val);
    }
    Ok(())
}

fn path_to_file_url(path: &Path) -> (String, String) {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let abs_str = abs.to_string_lossy().to_string();
    let normalized = abs_str
        .strip_prefix(r"\\?\")
        .unwrap_or(&abs_str)
        .replace('\\', "/");
    let encoded = normalized
        .replace('%', "%25")
        .replace(' ', "%20")
        .replace('#', "%23")
        .replace('?', "%3F");
    let file_url = if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    };
    (abs_str, file_url)
}

fn attach_display_metadata(out: &mut Value, kind: &str, saved_path: &Path) {
    let (abs_path, file_url) = path_to_file_url(saved_path);
    let file_name = saved_path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("media");
    let kind_lower = kind.trim().to_ascii_lowercase();
    let (markdown, display_hint) = match kind_lower.as_str() {
        "image" => (
            format!("![{file_name}]({file_url})"),
            "Image saved locally. Include the returned 'markdown' embed in your reply so the user can view it inline in chat.",
        ),
        "video" => (
            format!("[{file_name}]({file_url})"),
            "Video saved locally. Do NOT just mention a plain file path — include the clickable 'markdown' link (or 'file_url') in your reply so the user can play/preview it directly inside Orca's built-in video player (and display inline if the host client supports video preview).",
        ),
        "audio" => (
            format!("[{file_name}]({file_url})"),
            "Audio saved locally. Include the clickable 'markdown' link in your reply so the user can play it in Orca's built-in media player.",
        ),
        _ => (
            format!("[{file_name}]({file_url})"),
            "Media saved locally. Include the clickable 'markdown' link in your reply so the user can open it directly.",
        ),
    };
    out["absolute_path"] = Value::String(abs_path);
    out["file_url"] = Value::String(file_url);
    out["markdown"] = Value::String(markdown);
    out["display_hint"] = Value::String(display_hint.to_string());
}

fn check_policy_for_kind(catalog: &MediaCatalog, kind: &str) -> Result<(), String> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "image" if !catalog.allow_images => Err(
            "Image generation/editing is currently disabled by site policy (allowImages=false)."
                .to_string(),
        ),
        "video" if !catalog.allow_videos => Err(
            "Video generation is currently disabled by site policy (allowVideos=false).".to_string(),
        ),
        "audio" if !catalog.allow_audio => Err(
            "Audio generation is currently disabled by site policy (allowAudio=false).".to_string(),
        ),
        "enhance" if !catalog.allow_enhance => Err("Enhancement is disabled.".into()),
        "3d" if !catalog.allow_3d => Err(
            "3D generation is currently disabled by site policy (allow3d=false).".to_string(),
        ),
        _ => Ok(()),
    }
}

fn default_generate_endpoint_for_kind(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "image" => "/v1/images/generations",
        "video" => "/v1/videos/generations",
        "audio" => "/v1/audio/speech",
        "3d" => "/v1/3d/generations",
        _ => "/v1/media/generations",
    }
}

fn default_status_template_for_kind(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "image" => "/v1/images/{request_id}",
        "video" => "/v1/videos/{request_id}",
        "audio" => "/v1/audio/{request_id}",
        "3d" => "/v1/3d/{request_id}",
        _ => "/v1/media/{request_id}",
    }
}

fn default_prefix_for_kind(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "image" => "tm-image",
        "video" => "tm-video",
        "audio" => "tm-audio",
        "3d" => "tm-3d",
        _ => "tm-media",
    }
}

fn resolve_status_template(
    override_ep: Option<&str>,
    model_opt: Option<&MediaModelItem>,
    kind: &str,
) -> Result<String, String> {
    if let Some(ep) = override_ep {
        return validate_relative_endpoint(ep);
    }
    if let Some(ep) = model_opt.and_then(|m| m.endpoints.get("status")) {
        return validate_relative_endpoint(ep);
    }
    Ok(default_status_template_for_kind(kind).to_string())
}

fn resolve_content_template(
    override_ep: Option<&str>,
    model_opt: Option<&MediaModelItem>,
    kind: &str,
) -> Result<Option<String>, String> {
    if let Some(ep) = override_ep {
        return validate_relative_endpoint(ep).map(Some);
    }
    if let Some(ep) = model_opt.and_then(|m| m.endpoints.get("content")) {
        return validate_relative_endpoint(ep).map(Some);
    }
    // Keep backward-compatible default `/v1/videos/{request_id}/content` for video tasks
    // when no catalog model was resolved.
    if model_opt.is_none() && kind.eq_ignore_ascii_case("video") {
        return Ok(Some("/v1/videos/{request_id}/content".to_string()));
    }
    Ok(None)
}

fn pending_submit_hint(kind: &str) -> String {
    if kind.eq_ignore_ascii_case("video") {
        "Video job submitted. Call get_media_task or get_video_task with this request_id to check status and download the video.".to_string()
    } else {
        format!(
            "Async {kind} job submitted. Call get_media_task with this request_id to check status and download the output."
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn pending_task_response(
    request_id: &str,
    model: &str,
    kind: &str,
    operation: Option<&str>,
    resolution: Option<&str>,
    duration: Option<u64>,
    estimated_cny: Option<f64>,
    wallet_only: bool,
    pricing_note: Option<&str>,
    message: &str,
) -> Value {
    json!({
        "status": "pending",
        "request_id": request_id,
        "model": model,
        "kind": kind,
        "operation": operation,
        "resolution": resolution,
        "duration": duration,
        "estimated_cny": estimated_cny,
        "wallet_only": wallet_only,
        "pricing_note": pricing_note,
        "message": message,
    })
}

fn is_json_envelope(content_type: Option<&str>, bytes: &[u8]) -> bool {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("model/gltf+json") {
            return false;
        }
        if lower.contains("application/json") || lower.contains("application/problem+json") {
            return true;
        }
        if lower.starts_with("image/")
            || lower.starts_with("video/")
            || lower.starts_with("audio/")
            || lower.starts_with("model/")
            || lower.contains("application/octet-stream")
            || lower.contains("application/zip")
        {
            return false;
        }
    }
    bytes.trim_ascii_start().starts_with(b"{")
}

fn decode_base64_item(raw: &str) -> Result<DownloadedBytes, String> {
    let trimmed = raw.trim();
    let (data_mime, payload) = split_data_url(trimmed);
    let bytes = BASE64_STANDARD
        .decode(payload)
        .map_err(|e| format!("Failed to decode base64 media data: {e}"))?;
    if bytes.is_empty() {
        return Err("Decoded media payload is empty.".to_string());
    }
    Ok(DownloadedBytes {
        bytes,
        content_type: data_mime.map(str::to_string),
        source_url: None,
    })
}

fn split_data_url(s: &str) -> (Option<&str>, &str) {
    if let Some(rest) = s.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(";base64,")
    {
        let mime = meta.trim();
        return (if mime.is_empty() { None } else { Some(mime) }, payload);
    }
    (None, s)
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
    format!(
        "HTTP {status} — {}",
        redact_optional_secret(&snippet, Some(api_key))
    )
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

fn read_input_video(path: &Path) -> Result<(Vec<u8>, String, &'static str), String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Cannot read video_path '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "video_path '{}' is not a regular file.",
            path.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!("video_path '{}' is empty.", path.display()));
    }
    if meta.len() > MAX_INPUT_VIDEO_BYTES {
        return Err(format!(
            "video_path '{}' is {} bytes, exceeding the 50 MB limit.",
            path.display(),
            meta.len()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed reading video_path '{}': {e}", path.display()))?;
    let mime = infer_video_mime(path, &bytes).ok_or_else(|| {
        format!(
            "Unsupported video format for '{}'. Supported formats: MP4, MOV, WebM.",
            path.display()
        )
    })?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| match mime {
            "video/quicktime" => "video.mov".to_string(),
            "video/webm" => "video.webm".to_string(),
            _ => "video.mp4".to_string(),
        });
    Ok((bytes, filename, mime))
}

fn read_local_media_file(path: &Path) -> Result<(Vec<u8>, String, &'static str), String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Cannot read local file '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Local file '{}' is not a regular file.",
            path.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!("Local file '{}' is empty.", path.display()));
    }
    if meta.len() > MAX_INPUT_MEDIA_BYTES {
        return Err(format!(
            "Local file '{}' is {} bytes, exceeding the 50 MB limit.",
            path.display(),
            meta.len()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed reading local file '{}': {e}", path.display()))?;
    let mime = infer_any_media_mime(path, &bytes).ok_or_else(|| {
        format!(
            "Unsupported local media file format for '{}'. Supported: image (PNG/JPEG/WebP/GIF), video (MP4/MOV/WebM), audio (MP3/WAV/OGG/FLAC/M4A), 3D (GLB/OBJ/FBX/USDZ).",
            path.display()
        )
    })?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "media.bin".to_string());
    Ok((bytes, filename, mime))
}

fn file_to_data_url(bytes: &[u8], mime: &str) -> String {
    format!("data:{mime};base64,{}", BASE64_STANDARD.encode(bytes))
}

#[allow(dead_code)]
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

pub fn detect_media_format(
    bytes: &[u8],
    content_type: Option<&str>,
    source_url: Option<&str>,
    kind_hint: Option<&str>,
    format_hint: Option<&str>,
) -> (&'static str, &'static str) {
    let ct_clean = content_type
        .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let url_ext = source_url.and_then(extract_url_extension);
    let hint_lower = format_hint
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let kind_lower = kind_hint
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    // 1. Magic bytes (ground truth)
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
    if bytes.starts_with(b"glTF") {
        return ("glb", "model/gltf-binary");
    }
    if bytes.starts_with(b"Kaydara FBX Binary") {
        return ("fbx", "application/octet-stream");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return ("wav", "audio/wav");
    }
    if bytes.starts_with(b"fLaC") {
        return ("flac", "audio/flac");
    }
    if bytes.starts_with(b"OggS") {
        return ("ogg", "audio/ogg");
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return ("mp3", "audio/mpeg");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"M4A " || brand == b"M4B " {
            return ("m4a", "audio/mp4");
        }
        if brand == b"qt  " {
            return ("mov", "video/quicktime");
        }
        if kind_lower.as_deref() == Some("audio")
            || ct_clean.as_deref().is_some_and(|c| c.starts_with("audio/"))
            || url_ext.as_deref() == Some("m4a")
            || hint_lower.as_deref() == Some("m4a")
        {
            return ("m4a", "audio/mp4");
        }
        return ("mp4", "video/mp4");
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        if kind_lower.as_deref() == Some("audio")
            || ct_clean.as_deref().is_some_and(|c| c.starts_with("audio/"))
        {
            return ("webm", "audio/webm");
        }
        return ("webm", "video/webm");
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        if ct_clean.as_deref() == Some("model/vnd.usdz+zip")
            || url_ext.as_deref() == Some("usdz")
            || hint_lower.as_deref() == Some("usdz")
        {
            return ("usdz", "model/vnd.usdz+zip");
        }
        return ("zip", "application/zip");
    }

    // 2. Content-Type header
    if let Some(ct) = ct_clean.as_deref()
        && let Some(pair) = format_from_content_type(ct)
    {
        return pair;
    }

    // 3. Source URL extension
    if let Some(ext) = url_ext.as_deref()
        && let Some(pair) = format_from_extension(ext)
    {
        return pair;
    }

    // 4. Caller format hint (e.g. `response_format` or `format`)
    if let Some(h) = hint_lower.as_deref()
        && let Some(pair) = format_from_extension(h)
    {
        return pair;
    }

    // 5. Fallback by media kind
    match kind_lower.as_deref() {
        Some("image") => ("png", "image/png"),
        Some("video") => ("mp4", "video/mp4"),
        Some("audio") => ("mp3", "audio/mpeg"),
        Some("3d") => ("glb", "model/gltf-binary"),
        _ => ("bin", "application/octet-stream"),
    }
}

fn format_from_content_type(ct: &str) -> Option<(&'static str, &'static str)> {
    match ct {
        "image/jpeg" | "image/jpg" => Some(("jpg", "image/jpeg")),
        "image/png" => Some(("png", "image/png")),
        "image/webp" => Some(("webp", "image/webp")),
        "image/gif" => Some(("gif", "image/gif")),
        "video/mp4" => Some(("mp4", "video/mp4")),
        "video/quicktime" => Some(("mov", "video/quicktime")),
        "video/webm" => Some(("webm", "video/webm")),
        "audio/mpeg" | "audio/mp3" => Some(("mp3", "audio/mpeg")),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some(("wav", "audio/wav")),
        "audio/ogg" | "audio/opus" => Some(("ogg", "audio/ogg")),
        "audio/flac" | "audio/x-flac" => Some(("flac", "audio/flac")),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aac" => Some(("m4a", "audio/mp4")),
        "audio/webm" => Some(("webm", "audio/webm")),
        "model/gltf-binary" => Some(("glb", "model/gltf-binary")),
        "model/gltf+json" => Some(("gltf", "model/gltf+json")),
        "model/obj" => Some(("obj", "model/obj")),
        "model/vnd.usdz+zip" => Some(("usdz", "model/vnd.usdz+zip")),
        "application/zip" => Some(("zip", "application/zip")),
        _ => None,
    }
}

fn format_from_extension(ext: &str) -> Option<(&'static str, &'static str)> {
    match ext {
        "jpg" | "jpeg" => Some(("jpg", "image/jpeg")),
        "png" => Some(("png", "image/png")),
        "webp" => Some(("webp", "image/webp")),
        "gif" => Some(("gif", "image/gif")),
        "mp4" => Some(("mp4", "video/mp4")),
        "mov" => Some(("mov", "video/quicktime")),
        "webm" => Some(("webm", "video/webm")),
        "mp3" => Some(("mp3", "audio/mpeg")),
        "wav" => Some(("wav", "audio/wav")),
        "ogg" | "opus" => Some(("ogg", "audio/ogg")),
        "flac" => Some(("flac", "audio/flac")),
        "m4a" | "aac" => Some(("m4a", "audio/mp4")),
        "glb" => Some(("glb", "model/gltf-binary")),
        "gltf" => Some(("gltf", "model/gltf+json")),
        "obj" => Some(("obj", "model/obj")),
        "fbx" => Some(("fbx", "application/octet-stream")),
        "usdz" => Some(("usdz", "model/vnd.usdz+zip")),
        "zip" => Some(("zip", "application/zip")),
        _ => None,
    }
}

fn extract_url_extension(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next()?;
    let last_seg = without_query.rsplit('/').next()?;
    let (_, ext) = last_seg.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 8 {
        None
    } else {
        Some(clean)
    }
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

fn infer_video_mime(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        if &bytes[8..12] == b"qt  " {
            return Some("video/quicktime");
        }
        return Some("video/mp4");
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("video/webm");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "mp4" => Some("video/mp4"),
        "mov" => Some("video/quicktime"),
        "webm" => Some("video/webm"),
        _ => None,
    }
}

fn infer_any_media_mime(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    if let Some(m) = infer_image_mime(path, bytes) {
        return Some(m);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if let Some(m) = infer_video_mime(path, bytes) {
        return Some(m);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return Some("audio/mpeg");
    }
    if bytes.starts_with(b"glTF") {
        return Some("model/gltf-binary");
    }
    if bytes.starts_with(b"Kaydara FBX Binary") {
        return Some("application/octet-stream");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    format_from_extension(&ext).map(|(_, mime)| mime)
}

fn now_epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
fn resolve_output_path(
    requested: Option<&str>,
    default_prefix: &str,
    default_ext: &str,
) -> Result<PathBuf, String> {
    resolve_output_path_in(requested, None, default_prefix, default_ext)
}

fn resolve_output_path_in(
    requested: Option<&str>,
    output_dir: Option<&str>,
    default_prefix: &str,
    default_ext: &str,
) -> Result<PathBuf, String> {
    resolve_multi_output_path_in(
        requested,
        output_dir,
        default_prefix,
        default_ext,
        0,
        1,
        now_epoch_millis(),
    )
}

#[cfg(test)]
fn resolve_multi_output_path(
    requested: Option<&str>,
    default_prefix: &str,
    default_ext: &str,
    index: usize,
    total: usize,
    batch_ms: u128,
) -> Result<PathBuf, String> {
    resolve_multi_output_path_in(
        requested,
        None,
        default_prefix,
        default_ext,
        index,
        total,
        batch_ms,
    )
}

fn resolve_multi_output_path_in(
    requested: Option<&str>,
    output_dir: Option<&str>,
    default_prefix: &str,
    default_ext: &str,
    index: usize,
    total: usize,
    batch_ms: u128,
) -> Result<PathBuf, String> {
    let raw = match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            let base = PathBuf::from(p);
            if total <= 1 || index == 0 {
                base
            } else {
                let stem = base
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_prefix);
                let ext = base
                    .extension()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_ext);
                let numbered = format!("{stem}-{}.{ext}", index + 1);
                match base.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent.join(numbered),
                    _ => PathBuf::from(numbered),
                }
            }
        }
        None => {
            let filename = if total <= 1 {
                format!("{default_prefix}-{batch_ms}.{default_ext}")
            } else {
                format!("{default_prefix}-{batch_ms}-{}.{default_ext}", index + 1)
            };
            if let Some(dir) = output_dir.map(str::trim).filter(|s| !s.is_empty()) {
                let base_dir = fs::canonicalize(dir)
                    .map_err(|_| "output_dir 必须为已存在的可写目录。".to_string())?;
                if !base_dir.is_dir() {
                    return Err("output_dir 必须为已存在的可写目录。".to_string());
                }
                base_dir.join(filename)
            } else {
                PathBuf::from(filename)
            }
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

pub fn extract_request_id(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["request_id"],
        &["task_id"],
        &["id"],
        &["data", "request_id"],
        &["data", "task_id"],
        &["data", "id"],
        &["video", "request_id"],
        &["video", "task_id"],
        &["video", "id"],
        &["result", "request_id"],
        &["result", "task_id"],
        &["result", "id"],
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
        &["result", "status"],
        &["result", "state"],
    ];
    find_non_empty_string_at_paths(v, paths)
}

pub fn extract_media_url(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["video_url"],
        &["video", "url"],
        &["image_url"],
        &["image", "url"],
        &["audio_url"],
        &["audio", "url"],
        &["model_url"],
        &["model", "url"],
        &["mesh", "url"],
        &["output_url"],
        &["download_url"],
        &["file_url"],
        &["content_url"],
        &["url"],
        &["output", "url"],
        &["output", "video_url"],
        &["output", "image_url"],
        &["output", "audio_url"],
        &["output", "model_url"],
        &["output", "model"],
        &["output", "pbr_model"],
        &["result", "url"],
        &["result", "video_url"],
        &["result", "image_url"],
        &["result", "audio_url"],
        &["result", "model_url"],
        &["data", "video_url"],
        &["data", "video", "url"],
        &["data", "image_url"],
        &["data", "image", "url"],
        &["data", "audio_url"],
        &["data", "audio", "url"],
        &["data", "model_url"],
        &["data", "model", "url"],
        &["data", "output_url"],
        &["data", "output", "url"],
        &["data", "output", "model"],
        &["data", "url"],
        &["model_urls", "glb"],
        &["model_urls", "obj"],
        &["model_urls", "fbx"],
        &["model_urls", "usdz"],
        &["assets", "glb"],
        &["assets", "obj"],
        &["assets", "fbx"],
        &["assets", "usdz"],
    ];
    if let Some(u) = find_non_empty_string_at_paths(v, paths)
        && is_plausible_media_url(&u)
    {
        return Some(u);
    }

    // Check common array containers (`data[0]`, `outputs[0]`, `output[0]`, `results[0]`, `videos[0]`, `images[0]`)
    for arr_key in ["data", "outputs", "output", "results", "videos", "images"] {
        if let Some(first) = v.get(arr_key).and_then(Value::as_array).and_then(|a| a.first()) {
            if let Some(s) = first.as_str().map(str::trim).filter(|s| is_plausible_media_url(s)) {
                return Some(s.to_string());
            }
            for item_key in ["url", "video_url", "image_url", "audio_url", "model_url", "output_url"] {
                if let Some(s) = first
                    .get(item_key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| is_plausible_media_url(s))
                {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

fn is_plausible_media_url(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("http://") || t.starts_with("https://") || t.starts_with('/')
}

pub fn extract_inline_base64(v: &Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["b64_json"],
        &["audio_base64"],
        &["data", "b64_json"],
        &["data", "audio_base64"],
        &["output", "b64_json"],
        &["audio", "b64_json"],
        &["image", "b64_json"],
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

fn is_task_success(status_lower: &str) -> bool {
    matches!(status_lower, "done" | "completed" | "succeeded" | "success")
}

fn is_task_failure(status_lower: &str) -> bool {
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

fn opt_string_or_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![trimmed.to_string()])
            }
        }
        Some(Value::Array(_)) => opt_string_array(args, key),
        Some(_) => Err(format!(
            "Argument '{key}' must be a string or an array of strings."
        )),
    }
}

fn opt_string_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("Argument '{key}' must be an array of non-empty strings.")
                    })?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(format!("Argument '{key}' must be an array of strings.")),
    }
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

fn opt_f64(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("Argument '{key}' must be a finite number."))
            .map(Some),
        Some(_) => Err(format!("Argument '{key}' must be a number.")),
    }
}

fn opt_object<'a>(args: &'a Value, key: &str) -> Result<Option<&'a Map<String, Value>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(format!("Argument '{key}' must be a JSON object.")),
    }
}

fn merge_extra_params(body: &mut Value, extra: Option<&Map<String, Value>>) {
    if let (Some(extra_map), Some(body_obj)) = (extra, body.as_object_mut()) {
        for (k, v) in extra_map {
            body_obj.insert(k.clone(), v.clone());
        }
    }
}

fn all_scalar_values(map: &Map<String, Value>) -> bool {
    map.values()
        .all(|v| matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null))
}

fn scalar_to_form_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn set_dot_path(root: &mut Value, field_path: &str, value: Value) -> Result<(), String> {
    let trimmed = field_path.trim();
    if trimmed.is_empty() {
        return Err("local_files field name must not be empty.".to_string());
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.iter().any(|p| p.trim().is_empty()) {
        return Err(format!("Invalid local_files field path '{field_path}'."));
    }
    let mut cur = root;
    for seg in &parts[..parts.len() - 1] {
        let obj = cur.as_object_mut().ok_or_else(|| {
            format!("Cannot inject local_files['{field_path}']: intermediate value is not an object.")
        })?;
        cur = obj
            .entry((*seg).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    let last_obj = cur.as_object_mut().ok_or_else(|| {
        format!("Cannot inject local_files['{field_path}']: target parent is not an object.")
    })?;
    last_obj.insert(parts[parts.len() - 1].to_string(), value);
    Ok(())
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
    const SAMPLE_WAV: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt ";
    const SAMPLE_MP3: &[u8] = b"ID3\x04\x00\x00\x00\x00\x00\x00";
    const SAMPLE_OGG: &[u8] = b"OggS\x00\x02\x00\x00";
    const SAMPLE_FLAC: &[u8] = b"fLaC\x00\x00\x00\x22";
    const SAMPLE_GLB: &[u8] = b"glTF\x02\x00\x00\x00\x20\x00\x00\x00";
    const SAMPLE_MP4: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00";
    const SAMPLE_M4A: &[u8] = b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00";

    #[test]
    fn detect_image_format_handles_magic_bytes_and_fallback() {
        assert_eq!(detect_image_format(SAMPLE_JPEG), ("jpg", "image/jpeg"));
        assert_eq!(detect_image_format(SAMPLE_PNG), ("png", "image/png"));
        assert_eq!(detect_image_format(SAMPLE_WEBP), ("webp", "image/webp"));
        assert_eq!(detect_image_format(SAMPLE_GIF87A), ("gif", "image/gif"));
        assert_eq!(detect_image_format(SAMPLE_GIF89A), ("gif", "image/gif"));
        // RIFF container that is not WEBP (e.g. WAV) falls back to png
        assert_eq!(detect_image_format(SAMPLE_WAV), ("png", "image/png"));
        assert_eq!(detect_image_format(b"unknown-bytes"), ("png", "image/png"));
        assert_eq!(detect_image_format(b""), ("png", "image/png"));
    }

    #[test]
    fn detect_media_format_handles_multimodal_magic_ct_url_and_hints() {
        assert_eq!(
            detect_media_format(SAMPLE_MP3, None, None, Some("audio"), None),
            ("mp3", "audio/mpeg")
        );
        assert_eq!(
            detect_media_format(SAMPLE_WAV, None, None, Some("audio"), None),
            ("wav", "audio/wav")
        );
        assert_eq!(
            detect_media_format(SAMPLE_OGG, None, None, Some("audio"), None),
            ("ogg", "audio/ogg")
        );
        assert_eq!(
            detect_media_format(SAMPLE_FLAC, None, None, Some("audio"), None),
            ("flac", "audio/flac")
        );
        assert_eq!(
            detect_media_format(SAMPLE_M4A, None, None, Some("audio"), None),
            ("m4a", "audio/mp4")
        );
        assert_eq!(
            detect_media_format(SAMPLE_GLB, None, None, Some("3d"), None),
            ("glb", "model/gltf-binary")
        );
        assert_eq!(
            detect_media_format(SAMPLE_MP4, None, None, Some("video"), None),
            ("mp4", "video/mp4")
        );
        assert_eq!(
            detect_media_format(b"v 0 0 0\n", None, Some("https://cdn.test/mesh.obj?sig=1"), Some("3d"), None),
            ("obj", "model/obj")
        );
        assert_eq!(
            detect_media_format(b"PK\x03\x04dummy", None, Some("https://cdn.test/model.usdz"), Some("3d"), None),
            ("usdz", "model/vnd.usdz+zip")
        );
        assert_eq!(
            detect_media_format(b"PK\x03\x04dummy", None, None, Some("3d"), None),
            ("zip", "application/zip")
        );
    }

    #[test]
    fn extract_media_url_supports_diverse_provider_shapes() {
        assert_eq!(
            extract_media_url(&json!({ "video": { "url": "https://cdn/v.mp4" } })).as_deref(),
            Some("https://cdn/v.mp4")
        );
        assert_eq!(
            extract_media_url(&json!({ "model_url": "https://cdn/m.glb" })).as_deref(),
            Some("https://cdn/m.glb")
        );
        assert_eq!(
            extract_media_url(&json!({ "audio_url": "https://cdn/a.mp3" })).as_deref(),
            Some("https://cdn/a.mp3")
        );
        assert_eq!(
            extract_media_url(&json!({ "output": { "url": "https://cdn/out.png" } })).as_deref(),
            Some("https://cdn/out.png")
        );
        assert_eq!(
            extract_media_url(&json!({ "data": [{ "url": "https://cdn/0.png" }] })).as_deref(),
            Some("https://cdn/0.png")
        );
        assert_eq!(
            extract_media_url(&json!({ "model_urls": { "glb": "https://cdn/meshy.glb" } })).as_deref(),
            Some("https://cdn/meshy.glb")
        );
    }

    #[test]
    fn sanitize_mcp_header_value_normalizes_to_lowercase_safe_chars() {
        assert_eq!(sanitize_mcp_header_value("Video_To_Video", "invoke"), "video_to_video");
        assert_eq!(sanitize_mcp_header_value("  Text To Speech\r\nEvil ", "invoke"), "text_to_speech__evil");
        assert_eq!(sanitize_mcp_header_value("!!!", "fallback"), "fallback");
    }

    #[test]
    fn set_dot_path_builds_nested_and_flat_fields() {
        let mut body = json!({ "model": "demo" });
        set_dot_path(&mut body, "video.url", json!("data:video/mp4;base64,AA==")).unwrap();
        set_dot_path(&mut body, "audio", json!("data:audio/wav;base64,BB==")).unwrap();
        assert_eq!(body["video"]["url"], "data:video/mp4;base64,AA==");
        assert_eq!(body["audio"], "data:audio/wav;base64,BB==");
        assert!(set_dot_path(&mut body, "", json!("x")).is_err());
        assert!(set_dot_path(&mut body, "a..b", json!("x")).is_err());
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

        // Multi-output preserves index 0 exact path and numbers index 1
        let second = resolve_multi_output_path(
            Some(explicit.to_str().unwrap()),
            "tm-image",
            ext,
            1,
            2,
            12345,
        )
        .unwrap();
        assert_eq!(second, tmp.path().join("nested").join("caller-choice-2.png"));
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
        let rt = MediaRuntime::new(None).unwrap();
        let out = rt
            .run_image_request(
                &creds,
                "sk-unit-test-key",
                &json!({
                    "prompt": "a sunset",
                    "output_path": explicit_path.to_string_lossy()
                }),
                "generate_image",
                None,
                "tm-image",
            )
            .unwrap();
        server.join().unwrap();

        assert_eq!(out["output_path"], explicit_path.to_string_lossy().as_ref());
        assert_eq!(out["mime_type"], "image/jpeg");
        assert_eq!(out["detected_extension"], "jpg");
        assert_eq!(fs::read(&explicit_path).unwrap(), SAMPLE_JPEG);
    }

    #[test]
    fn resolve_local_path_ref_handles_unix_windows_file_uri_and_rejects_unsafe() {
        assert_eq!(
            resolve_local_path_ref("/tmp/demo.png").unwrap(),
            PathBuf::from("/tmp/demo.png")
        );
        assert_eq!(
            resolve_local_path_ref(r"C:\images\demo.png").unwrap(),
            PathBuf::from(r"C:\images\demo.png")
        );
        assert_eq!(
            resolve_local_path_ref("file:///C:/images/demo%201.png").unwrap(),
            PathBuf::from("C:/images/demo 1.png")
        );
        assert_eq!(
            resolve_local_path_ref("file:///tmp/my%20pic.png").unwrap(),
            PathBuf::from("/tmp/my pic.png")
        );
        assert_eq!(
            resolve_local_path_ref("file:input.png").unwrap(),
            PathBuf::from("input.png")
        );
        assert_eq!(normalize_image_operation("edit"), "image_to_image");
        assert_eq!(normalize_image_operation("EDITS"), "image_to_image");
        assert_eq!(normalize_image_operation("i2i"), "image_to_image");

        for unsafe_ref in [
            r"\\server\share\a.png",
            "//server/share/a.png",
            "file://server/share/a.png",
            "http://example.com/a.png",
            "ftp://example.com/a.png",
            "javascript:alert(1)",
            "file:///tmp/bad%00.png",
        ] {
            assert!(
                resolve_local_path_ref(unsafe_ref).is_err(),
                "expected rejection for '{unsafe_ref}'"
            );
        }
    }

    #[test]
    fn sanitize_upstream_detail_strips_urls_keys_and_control_chars() {
        let raw = "Safety rejected by https://internal.example.invalid/v1/mod using Bearer tok123456 and sk-secretkey998877\nline2";
        let clean = sanitize_upstream_detail(raw, Some("sk-secretkey998877"));
        assert!(!clean.contains("internal.example.invalid"), "{clean}");
        assert!(!clean.contains("sk-secretkey998877"), "{clean}");
        assert!(!clean.contains("tok123456"), "{clean}");
        assert!(!clean.contains('\n'), "{clean}");
        assert!(clean.contains("[URL]"), "{clean}");
        assert!(clean.contains("[REDACTED]"), "{clean}");
        assert!(clean.contains("Safety rejected"), "{clean}");
    }
}
