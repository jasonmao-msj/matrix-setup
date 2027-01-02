use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};
use tempfile::TempDir;

const TEST_SECRET: &str = "sk-tm-super-secret-e2e-998877";
const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE,
];
const TINY_JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
];
const TINY_WEBP: &[u8] = b"RIFF\x14\x00\x00\x00WEBPVP8 \x08\x00\x00\x00\x00\x00\x00\x00";
const FAKE_MP4: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom";
const FAKE_MP3: &[u8] = b"ID3\x04\x00\x00\x00\x00\x00\x00fake-mp3-audio-frames";
const FAKE_WAV: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00";
const FAKE_GLB: &[u8] = b"glTF\x02\x00\x00\x00\x1c\x00\x00\x00\x00\x00\x00\x00JSON{}";

#[derive(Default)]
struct MockState {
    allow_images: AtomicBool,
    allow_videos: AtomicBool,
    pricing_unavailable: AtomicBool,
    echo_secret_error: AtomicBool,
    video_polls: AtomicUsize,
    pricing_hits: AtomicUsize,
    cdn_url: Mutex<String>,
    image_return_url: Mutex<Option<String>>,
    video_content_redirect: Mutex<Option<String>>,
    captured_edit_body: Mutex<Vec<u8>>,
    captured_edit_ct: Mutex<String>,
    captured_video_submit: Mutex<Option<Value>>,
    captured_mcp_headers: Mutex<Vec<(String, String, Option<String>, Option<String>, Option<String>)>>,
    cdn_saw_auth: AtomicBool,
    cdn_saw_mcp_headers: AtomicBool,
}

impl MockState {
    fn new() -> Self {
        Self {
            allow_images: AtomicBool::new(true),
            allow_videos: AtomicBool::new(true),
            ..Default::default()
        }
    }
}

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock accept()
        if let Some(addr) = self.base_url.strip_prefix("http://") {
            let _ = TcpStream::connect(addr);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_server<F>(handler: F) -> MockServer
where
    F: Fn(&str, &str, &HashMap<String, String>, &[u8]) -> (u16, String, Vec<u8>)
        + Send
        + Sync
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handler = Arc::new(handler);

    let handle = thread::spawn(move || {
        for stream_res in listener.incoming() {
            if stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream_res else {
                continue;
            };
            let h = handler.clone();
            thread::spawn(move || {
                if let Some((method, path, headers, body)) = read_http_request(&mut stream) {
                    let (status, content_type, resp_body) = h(&method, &path, &headers, &body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        503 => "Service Unavailable",
                        _ => "Status",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&resp_body);
                    let _ = stream.flush();
                }
            });
        }
    });

    MockServer {
        base_url: format!("http://{addr}"),
        stop,
        handle: Some(handle),
    }
}

fn read_http_request(
    stream: &mut TcpStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    let mut content_length: usize = 0;
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_string();
            if kl == "content-length" {
                content_length = vl.parse().unwrap_or(0);
            } else if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
            headers.insert(kl, vl);
        }
    }

    let mut body = Vec::new();
    if is_chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).ok()? == 0 {
                break;
            }
            let size = usize::from_str_radix(size_line.trim(), 16).ok()?;
            if size == 0 {
                let mut trail = String::new();
                let _ = reader.read_line(&mut trail);
                break;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk).ok()?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if content_length > 0 {
        body.resize(content_length, 0);
        reader.read_exact(&mut body).ok()?;
    }

    Some((method, path, headers, body))
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_tm-media")
}

fn write_grok_config(home: &Path, gateway_url: &str) {
    let grok = home.join(".grok");
    fs::create_dir_all(&grok).unwrap();
    fs::write(
        grok.join("config.toml"),
        format!(
            "[models]\ndefault = \"grok-4.7\"\n\n[model.\"grok-4.7\"]\nbase_url = \"{gateway_url}/v1\"\napi_key = \"{TEST_SECRET}\"\n"
        ),
    )
    .unwrap();
}

fn send_rpc(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, req: &Value) -> Value {
    let line = serde_json::to_string(req).unwrap();
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();
    let mut resp_line = String::new();
    let n = stdout.read_line(&mut resp_line).unwrap();
    assert!(n > 0, "unexpected EOF waiting for response to {req}");
    serde_json::from_str(&resp_line).unwrap()
}

fn call_tool(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    id: u64,
    name: &str,
    args: Value,
) -> (bool, String) {
    let resp = send_rpc(
        stdin,
        stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }),
    );
    assert_eq!(resp["id"], id);
    let is_error = resp["result"]["isError"].as_bool().unwrap();
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    (is_error, text)
}

#[test]
fn cli_version_and_self_check_never_leak_secret() {
    let tmp = TempDir::new().unwrap();
    write_grok_config(tmp.path(), "http://127.0.0.1:45678");

    let ver = Command::new(bin_path()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let ver_out = String::from_utf8(ver.stdout).unwrap();
    assert!(ver_out.starts_with("tm-media "));

    let sc = Command::new(bin_path())
        .args(["--self-check", "--host", "grok"])
        .env("TM_MEDIA_HOME", tmp.path())
        .env_remove("TM_MEDIA_API_KEY")
        .env_remove("TM_MEDIA_GATEWAY_URL")
        .env_remove("TM_MEDIA_SITE_URL")
        .output()
        .unwrap();
    assert!(sc.status.success());
    let sc_stdout = String::from_utf8(sc.stdout).unwrap();
    let sc_stderr = String::from_utf8(sc.stderr).unwrap();
    assert!(!sc_stdout.contains(TEST_SECRET));
    assert!(!sc_stderr.contains(TEST_SECRET));
    let parsed: Value = serde_json::from_str(&sc_stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["hasApiKey"], true);
    assert_eq!(parsed["credentialSource"], "grok:config.toml");
    assert_eq!(parsed["gatewayBaseUrl"], "http://127.0.0.1:45678");
    assert_eq!(parsed["siteUrl"], "http://127.0.0.1:45678");

    // Empty home -> ok: false, exit 0
    let empty_home = TempDir::new().unwrap();
    let sc_empty = Command::new(bin_path())
        .arg("--self-check")
        .env("TM_MEDIA_HOME", empty_home.path())
        .env_remove("TM_MEDIA_API_KEY")
        .env_remove("TOKEN_MATRIX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    assert!(sc_empty.status.success());
    let parsed_empty: Value = serde_json::from_slice(&sc_empty.stdout).unwrap();
    assert_eq!(parsed_empty["ok"], false);
    assert_eq!(parsed_empty["hasApiKey"], false);
}

#[test]
fn full_mcp_stdio_flow_with_mock_gateway() {
    let state = Arc::new(MockState::new());
    let st_cdn = state.clone();
    let cdn = spawn_mock_server(move |_method, path, headers, _body| {
        if headers.contains_key("authorization") {
            st_cdn.cdn_saw_auth.store(true, Ordering::SeqCst);
        }
        if headers.keys().any(|k| k.starts_with("x-tm-mcp")) {
            st_cdn.cdn_saw_mcp_headers.store(true, Ordering::SeqCst);
        }
        if path == "/cdn/img.png" {
            return (200, "image/png".to_string(), TINY_PNG.to_vec());
        }
        if path == "/cdn/video.mp4" {
            return (200, "video/mp4".to_string(), FAKE_MP4.to_vec());
        }
        (404, "text/plain".to_string(), b"not found".to_vec())
    });
    *state.cdn_url.lock().unwrap() = cdn.base_url.clone();

    let st = state.clone();
    let gateway = spawn_mock_server(move |method, path, headers, body| {
        if method == "GET" && path == "/api/media-pricing" {
            st.pricing_hits.fetch_add(1, Ordering::SeqCst);
            if st.pricing_unavailable.load(Ordering::SeqCst) {
                return (503, "text/plain".to_string(), b"down".to_vec());
            }
            let payload = json!({
                "allowImages": st.allow_images.load(Ordering::SeqCst),
                "allowVideos": st.allow_videos.load(Ordering::SeqCst),
                "apiBaseUrl": "https://token-matrix.com",
                "items": [
                    {
                        "model": "grok-imagine-image-2.0",
                        "name": "Grok Imagine 2.0",
                        "family": "grok",
                        "kind": "image",
                        "unit": "per_image",
                        "priceCny": 0.03,
                        "spec": "1K / 2K",
                        "tools": "all",
                        "walletOnly": false,
                        "enabled": true,
                        "endpoints": {
                            "generate": "/v1/images/generations",
                            "edit": "/v1/images/edits"
                        }
                    },
                    {
                        "model": "grok-imagine-video-1.5",
                        "name": "Grok Imagine Video 1.5",
                        "family": "grok",
                        "kind": "video",
                        "unit": "per_second",
                        "tiersCny": { "480p": 0.2, "720p": 0.24, "1080p": 0.3 },
                        "minDurationSeconds": 1,
                        "maxDurationSeconds": 15,
                        "defaultDurationSeconds": 8,
                        "spec": "1-15s",
                        "tools": "wallet",
                        "walletOnly": true,
                        "enabled": true,
                        "endpoints": {
                            "generate": "/v1/videos/generations",
                            "status": "/v1/videos/{request_id}",
                            "content": "/v1/videos/{request_id}/content",
                            "edit": "/v1/videos/edits",
                            "extend": "/v1/videos/extensions"
                        }
                    }
                ]
            });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        // Everything under /v1 requires Bearer token.
        let expected_auth = format!("Bearer {TEST_SECRET}");
        if headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str()) {
            return (
                401,
                "application/json".to_string(),
                json!({ "error": { "message": "unauthorized" } })
                    .to_string()
                    .into_bytes(),
            );
        }

        if method == "GET" && path == "/v1/models" {
            let payload = json!({
                "data": [
                    { "id": "grok-imagine-image-9.9" },
                    { "id": "seedance-2.0" },
                    { "id": "elevenlabs-multilingual-v2" },
                    { "id": "tripo-v2.5" },
                    { "id": "gpt-5" }
                ]
            });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        if method == "POST" && path == "/v1/images/generations" {
            if st.echo_secret_error.load(Ordering::SeqCst) {
                let msg = format!("bad key provided: {TEST_SECRET}");
                return (
                    500,
                    "application/json".to_string(),
                    json!({ "error": { "message": msg } })
                        .to_string()
                        .into_bytes(),
                );
            }
            if let Some(url) = st.image_return_url.lock().unwrap().clone() {
                let payload = json!({ "data": [{ "url": url }] });
                return (
                    200,
                    "application/json".to_string(),
                    payload.to_string().into_bytes(),
                );
            }
            let b64 = BASE64_STANDARD.encode(TINY_PNG);
            let payload = json!({ "data": [{ "b64_json": b64 }] });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        if method == "GET" && path == "/same-origin/img.png" {
            st.captured_mcp_headers.lock().unwrap().push((
                method.to_string(),
                path.to_string(),
                headers.get("x-tm-mcp").cloned(),
                headers.get("x-tm-mcp-tool").cloned(),
                headers.get("x-tm-mcp-op").cloned(),
            ));
            return (200, "image/png".to_string(), TINY_PNG.to_vec());
        }

        if method == "POST" && path == "/v1/images/edits" {
            st.captured_mcp_headers.lock().unwrap().push((
                method.to_string(),
                path.to_string(),
                headers.get("x-tm-mcp").cloned(),
                headers.get("x-tm-mcp-tool").cloned(),
                headers.get("x-tm-mcp-op").cloned(),
            ));
            *st.captured_edit_ct.lock().unwrap() =
                headers.get("content-type").cloned().unwrap_or_default();
            *st.captured_edit_body.lock().unwrap() = body.to_vec();
            let b64 = BASE64_STANDARD.encode(TINY_PNG);
            let payload = json!({ "data": [{ "b64_json": b64 }] });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        if method == "POST" && path == "/v1/videos/generations" {
            let parsed: Value = serde_json::from_slice(body).unwrap();
            *st.captured_video_submit.lock().unwrap() = Some(parsed);
            st.video_polls.store(0, Ordering::SeqCst);
            let payload = json!({ "data": { "task_id": "vid-req-42" } });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        if method == "GET" && path == "/v1/videos/vid-req-42" {
            st.captured_mcp_headers.lock().unwrap().push((
                method.to_string(),
                path.to_string(),
                headers.get("x-tm-mcp").cloned(),
                headers.get("x-tm-mcp-tool").cloned(),
                headers.get("x-tm-mcp-op").cloned(),
            ));
            let poll = st.video_polls.fetch_add(1, Ordering::SeqCst);
            let status = if poll == 0 { "pending" } else { "done" };
            let payload = json!({ "status": status });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        if method == "GET" && path == "/v1/videos/vid-req-42/content" {
            st.captured_mcp_headers.lock().unwrap().push((
                method.to_string(),
                path.to_string(),
                headers.get("x-tm-mcp").cloned(),
                headers.get("x-tm-mcp-tool").cloned(),
                headers.get("x-tm-mcp-op").cloned(),
            ));
            if let Some(redirect) = st.video_content_redirect.lock().unwrap().clone() {
                let payload = json!({ "url": redirect });
                return (
                    200,
                    "application/json".to_string(),
                    payload.to_string().into_bytes(),
                );
            }
            return (200, "video/mp4".to_string(), FAKE_MP4.to_vec());
        }

        (404, "text/plain".to_string(), b"not found".to_vec())
    });

    let tmp = TempDir::new().unwrap();
    write_grok_config(tmp.path(), &gateway.base_url);

    let mut child = Command::new(bin_path())
        .env("TM_MEDIA_LEGACY_TOOLS", "1")
        .env("TM_MEDIA_HOME", tmp.path())
        .env("TM_MEDIA_POLL_INTERVAL_MS", "20")
        .env("TM_MEDIA_MAX_WAIT_SECS", "5")
        .env("TM_MEDIA_API_KEY", TEST_SECRET)
        .env("TM_MEDIA_GATEWAY_URL", &gateway.base_url)
        .env_remove("TM_MEDIA_SITE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tm-media");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. initialize
    let init = send_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "tm-media");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert!(init["result"]["instructions"].as_str().unwrap().contains("list_media_models"));

    // 2. notification produces no response
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    )
    .unwrap();
    stdin.flush().unwrap();

    // 3. ping, resources/list, prompts/list, tools/list
    let ping = send_rpc(&mut stdin, &mut stdout, &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    assert_eq!(ping["result"], json!({}));
    let res_list = send_rpc(&mut stdin, &mut stdout, &json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }));
    assert_eq!(res_list["result"]["resources"], json!([]));
    let prompts_list = send_rpc(&mut stdin, &mut stdout, &json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }));
    assert_eq!(prompts_list["result"]["prompts"], json!([]));
    let tools_list = send_rpc(&mut stdin, &mut stdout, &json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }));
    let listed_names: Vec<&str> = tools_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        listed_names,
        vec![
            "list_media_models",
            "generate_image",
            "generate_video",
            "get_media_task",
        ]
    );

    // 4. list_media_models (cached across calls unless refresh=true)
    let (err, text) = call_tool(&mut stdin, &mut stdout, 6, "list_media_models", json!({}));
    assert!(!err, "{text}");
    let listed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(listed["count"], 2);
    assert_eq!(state.pricing_hits.load(Ordering::SeqCst), 1);

    let (err, text) = call_tool(&mut stdin, &mut stdout, 7, "list_media_models", json!({ "kind": "video" }));
    assert!(!err, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["count"], 1);
    assert_eq!(state.pricing_hits.load(Ordering::SeqCst), 1);

    let (err, _text) = call_tool(&mut stdin, &mut stdout, 8, "list_media_models", json!({ "refresh": true }));
    assert!(!err);
    assert_eq!(state.pricing_hits.load(Ordering::SeqCst), 2);

    // 5. generate_image (b64_json)
    let img_b64_path = tmp.path().join("out/b64.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        9,
        "generate_image",
        json!({ "prompt": "a cat", "output_path": img_b64_path }),
    );
    assert!(!err, "{text}");
    assert_eq!(fs::read(&img_b64_path).unwrap(), TINY_PNG);
    let img_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(img_meta["model"], "grok-imagine-image-2.0");
    assert_eq!(img_meta["mime_type"], "image/png");
    assert_eq!(img_meta["detected_extension"], "png");
    assert_eq!(img_meta["estimated_cny"], 0.03);
    assert!(!text.contains(TEST_SECRET));

    // 6. generate_image (same-origin URL -> sends Bearer auth)
    *state.image_return_url.lock().unwrap() = Some(format!("{}/same-origin/img.png", gateway.base_url));
    let img_same_path = tmp.path().join("out/same.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        10,
        "generate_image",
        json!({ "prompt": "a dog", "output_path": img_same_path }),
    );
    assert!(!err, "{text}");
    assert_eq!(fs::read(&img_same_path).unwrap(), TINY_PNG);

    // 7. generate_image (cross-origin CDN URL -> MUST NOT send Bearer auth)
    *state.image_return_url.lock().unwrap() = Some(format!("{}/cdn/img.png", cdn.base_url));
    let img_cdn_path = tmp.path().join("out/cdn.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        11,
        "generate_image",
        json!({ "prompt": "a bird", "output_path": img_cdn_path }),
    );
    assert!(!err, "{text}");
    assert_eq!(fs::read(&img_cdn_path).unwrap(), TINY_PNG);
    assert!(!state.cdn_saw_auth.load(Ordering::SeqCst), "Bearer token leaked to cross-origin CDN!");

    // 8. edit_image (multipart upload)
    *state.image_return_url.lock().unwrap() = None;
    let edit_out_path = tmp.path().join("out/edited.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        12,
        "edit_image",
        json!({
            "image_path": img_b64_path,
            "prompt": "make it neon",
            "size": "1024x1024",
            "output_path": edit_out_path
        }),
    );
    assert!(!err, "{text}");
    assert_eq!(fs::read(&edit_out_path).unwrap(), TINY_PNG);
    let edit_ct = state.captured_edit_ct.lock().unwrap().clone();
    let edit_body = String::from_utf8_lossy(&state.captured_edit_body.lock().unwrap()).to_string();
    assert!(edit_ct.contains("multipart/form-data"), "unexpected CT: {edit_ct}");
    assert!(edit_body.contains("name=\"model\""));
    assert!(edit_body.contains("make it neon"));
    assert!(edit_body.contains("name=\"image\""));
    assert!(edit_body.contains("b64.png"));

    // 9. generate_video (duration bounds error)
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        13,
        "generate_video",
        json!({ "prompt": "waves", "duration": 99 }),
    );
    assert!(err);
    assert!(text.contains("maximum is 15s"), "{text}");

    // 10. generate_video (submit with unified `image` arg -> aligned `image.url` -> pending -> done -> direct MP4 download + Orca display metadata)
    let vid_path = tmp.path().join("out/vid1.mp4");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        14,
        "generate_video",
        json!({
            "prompt": "ocean waves",
            "resolution": "1080p",
            "duration": 5,
            "image": img_b64_path,
            "output_path": vid_path
        }),
    );
    assert!(!err, "{text}");
    assert_eq!(fs::read(&vid_path).unwrap(), FAKE_MP4);
    let vid_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(vid_meta["status"], "done");
    assert_eq!(vid_meta["estimated_cny"], 1.5);
    assert!(vid_meta["file_url"].as_str().unwrap().starts_with("file://"));
    assert!(vid_meta["markdown"].as_str().unwrap().starts_with("[vid1.mp4](file://"));
    assert!(vid_meta["display_hint"].as_str().unwrap().contains("Orca"));
    let submitted = state.captured_video_submit.lock().unwrap().clone().unwrap();
    assert!(
        submitted["image"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "expected image.url data URL, got: {submitted}"
    );
    assert!(submitted.get("image_url").is_none());

    // 11. generate_video (wait: false) -> get_video_task (wait: true) via JSON redirect to cross-origin CDN
    *state.video_content_redirect.lock().unwrap() = Some(format!("{}/cdn/video.mp4", cdn.base_url));
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        15,
        "generate_video",
        json!({ "prompt": "sunset", "wait": false }),
    );
    assert!(!err, "{text}");
    let pending: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["request_id"], "vid-req-42");

    let vid2_path = tmp.path().join("out/vid2.mp4");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        16,
        "get_video_task",
        json!({
            "request_id": "vid-req-42",
            "output_path": vid2_path,
            "wait": true
        }),
    );
    assert!(!err, "{text}");
    assert_eq!(fs::read(&vid2_path).unwrap(), FAKE_MP4);
    assert!(!state.cdn_saw_auth.load(Ordering::SeqCst), "Bearer token leaked to CDN video redirect!");
    assert!(
        !state.cdn_saw_mcp_headers.load(Ordering::SeqCst),
        "X-TM-MCP telemetry headers leaked to cross-origin CDN!"
    );

    // Verify telemetry headers on same-origin download, edit_image, and get_video_task poll/download
    {
        let expected_mcp = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
        let hdrs = state.captured_mcp_headers.lock().unwrap();
        assert!(
            hdrs.iter().any(|(_, p, m, t, o)| {
                p == "/same-origin/img.png"
                    && m.as_deref() == Some(expected_mcp.as_str())
                    && t.as_deref() == Some("generate_image")
                    && o.as_deref() == Some("download")
            }),
            "missing X-TM-MCP headers on same-origin image download: {hdrs:?}"
        );
        assert!(
            hdrs.iter().any(|(_, p, m, t, o)| {
                p == "/v1/images/edits"
                    && m.as_deref() == Some(expected_mcp.as_str())
                    && t.as_deref() == Some("edit_image")
                    && o.as_deref() == Some("image_to_image")
            }),
            "missing X-TM-MCP headers on edit_image: {hdrs:?}"
        );
        assert!(
            hdrs.iter().any(|(_, p, m, t, o)| {
                p == "/v1/videos/vid-req-42"
                    && m.as_deref() == Some(expected_mcp.as_str())
                    && t.as_deref() == Some("get_video_task")
                    && o.as_deref() == Some("poll")
            }),
            "missing X-TM-MCP headers on get_video_task poll: {hdrs:?}"
        );
        assert!(
            hdrs.iter().any(|(_, p, m, t, o)| {
                p == "/v1/videos/vid-req-42/content"
                    && m.as_deref() == Some(expected_mcp.as_str())
                    && t.as_deref() == Some("get_video_task")
                    && o.as_deref() == Some("download")
            }),
            "missing X-TM-MCP headers on get_video_task download: {hdrs:?}"
        );
    }

    // 12. secret redaction on upstream error echoing API key
    state.echo_secret_error.store(true, Ordering::SeqCst);
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        17,
        "generate_image",
        json!({ "prompt": "should fail" }),
    );
    assert!(err);
    assert!(!text.contains(TEST_SECRET), "SECRET LEAKED: {text}");
    assert!(text.contains("[REDACTED]"), "{text}");
    state.echo_secret_error.store(false, Ordering::SeqCst);

    // 13. disabled switches (allowImages=false, allowVideos=false)
    state.allow_images.store(false, Ordering::SeqCst);
    state.allow_videos.store(false, Ordering::SeqCst);
    let (err, _text) = call_tool(&mut stdin, &mut stdout, 18, "list_media_models", json!({ "refresh": true }));
    assert!(!err);
    let (err, text) = call_tool(&mut stdin, &mut stdout, 19, "generate_image", json!({ "prompt": "blocked" }));
    assert!(err);
    assert!(text.contains("allowImages=false"), "{text}");
    let (err, text) = call_tool(&mut stdin, &mut stdout, 20, "generate_video", json!({ "prompt": "blocked" }));
    assert!(err);
    assert!(text.contains("allowVideos=false"), "{text}");

    // 14. /v1/models fallback when /api/media-pricing returns 503 (now also synthesizes audio & 3d)
    state.pricing_unavailable.store(true, Ordering::SeqCst);
    let (err, text) = call_tool(&mut stdin, &mut stdout, 21, "list_media_models", json!({ "refresh": true }));
    assert!(!err, "{text}");
    let fb: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(fb["source"], "models-fallback");
    assert_eq!(fb["count"], 4);
    assert!(fb["pricingNote"].as_str().unwrap().contains("unreachable"));
    assert!(fb["models"][0]["priceCny"].is_null());

    // Close stdin -> clean EOF exit 0, and verify stderr contains no secret.
    drop(stdin);
    let mut stderr_out = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr_out).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "expected exit 0, got {status}, stderr: {stderr_out}");
    assert!(!stderr_out.contains(TEST_SECRET));
}

#[test]
fn universal_multimodal_v2_e2e_covers_all_modalities_routing_and_security() {
    #[derive(Default)]
    struct V2State {
        allow_audio: AtomicBool,
        allow_3d: AtomicBool,
        audio_return_json: AtomicBool,
        polls_3d: AtomicUsize,
        requests_log: Mutex<Vec<(String, String, Value)>>,
        headers_log: Mutex<Vec<(String, String, Option<String>, Option<String>, Option<String>)>>,
        cdn_saw_auth: AtomicBool,
        cdn_saw_mcp_headers: AtomicBool,
    }

    let state = Arc::new(V2State {
        allow_audio: AtomicBool::new(true),
        allow_3d: AtomicBool::new(true),
        ..Default::default()
    });

    let cdn_st = state.clone();
    let cdn = spawn_mock_server(move |_method, path, headers, _body| {
        if headers.contains_key("authorization") {
            cdn_st.cdn_saw_auth.store(true, Ordering::SeqCst);
        }
        if headers.keys().any(|k| k.starts_with("x-tm-mcp")) {
            cdn_st.cdn_saw_mcp_headers.store(true, Ordering::SeqCst);
        }
        if path == "/assets/mesh.glb" {
            return (200, "model/gltf-binary".to_string(), FAKE_GLB.to_vec());
        }
        (404, "text/plain".to_string(), b"not found".to_vec())
    });
    let cdn_base = cdn.base_url.clone();

    let st = state.clone();
    let gateway = spawn_mock_server(move |method, path, headers, body| {
        if method == "GET" && path == "/api/media-pricing" {
            let payload = json!({
                "schemaVersion": 2,
                "allowImages": true,
                "allowVideos": true,
                "allowAudio": st.allow_audio.load(Ordering::SeqCst),
                "allow3d": st.allow_3d.load(Ordering::SeqCst),
                "items": [
                    {
                        "model": "gpt-image-2.6-sunburst",
                        "name": "GPT Image 2.6",
                        "family": "openai",
                        "kind": "image",
                        "unit": "per_image",
                        "tiersCny": { "1K": 0.05, "2K": 0.12, "4K": 0.25 },
                        "operations": ["text_to_image", "image_to_image", "image_upscale"],
                        "default": true,
                        "enabled": true,
                        "endpoints": {
                            "generate": "/v1/images/generations",
                            "edit": "/v1/images/edits",
                            "upscale": "/v1/images/upscale"
                        }
                    },
                    {
                        "model": "seedance-2.0",
                        "name": "Seedance 2.0",
                        "family": "seed",
                        "kind": "video",
                        "unit": "per_second",
                        "tiersCny": { "720p": 0.25, "1080p": 0.4 },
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
                        "tiersCny": { "720p": 0.24, "1080p": 0.3 },
                        "minDurationSeconds": 1,
                        "maxDurationSeconds": 15,
                        "defaultDurationSeconds": 6,
                        "operations": ["text_to_video", "video_to_video", "video_extend"],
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
                            "status": "/v1/3d/{request_id}"
                        }
                    },
                    {
                        "model": "future-avatar-v1",
                        "name": "Future Avatar",
                        "family": "future",
                        "kind": "avatar",
                        "unit": "per_request",
                        "priceCny": 0.9,
                        "operations": ["lip_sync"],
                        "default": true,
                        "enabled": true,
                        "endpoints": {
                            "lip_sync": "/v1/avatar/lipsync"
                        }
                    }
                ]
            });
            return (200, "application/json".to_string(), payload.to_string().into_bytes());
        }

        let expected_auth = format!("Bearer {TEST_SECRET}");
        if headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str()) {
            return (
                401,
                "application/json".to_string(),
                json!({ "error": { "message": "unauthorized" } }).to_string().into_bytes(),
            );
        }

        let parsed_body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        st.requests_log
            .lock()
            .unwrap()
            .push((method.to_string(), path.to_string(), parsed_body.clone()));
        st.headers_log.lock().unwrap().push((
            method.to_string(),
            path.to_string(),
            headers.get("x-tm-mcp").cloned(),
            headers.get("x-tm-mcp-tool").cloned(),
            headers.get("x-tm-mcp-op").cloned(),
        ));

        if method == "POST" && path == "/v1/images/generations" {
            let n = parsed_body.get("n").and_then(Value::as_u64).unwrap_or(1);
            let items: Vec<Value> = (0..n)
                .map(|i| {
                    let raw = if i % 2 == 0 { TINY_PNG } else { TINY_JPEG };
                    json!({ "b64_json": BASE64_STANDARD.encode(raw) })
                })
                .collect();
            return (
                200,
                "application/json".to_string(),
                json!({ "data": items }).to_string().into_bytes(),
            );
        }

        if method == "POST" && path == "/v1/images/upscale" {
            return (
                200,
                "application/json".to_string(),
                json!({ "data": [{ "b64_json": BASE64_STANDARD.encode(TINY_PNG) }] })
                    .to_string()
                    .into_bytes(),
            );
        }

        if method == "POST"
            && matches!(
                path,
                "/v1/videos/generations" | "/v1/videos/edits" | "/v1/videos/extensions"
            )
        {
            return (
                200,
                "application/json".to_string(),
                json!({ "request_id": "vid-v2-1" }).to_string().into_bytes(),
            );
        }

        if method == "GET" && path == "/v1/videos/vid-v2-1" {
            return (
                200,
                "application/json".to_string(),
                json!({ "status": "done" }).to_string().into_bytes(),
            );
        }

        if method == "GET" && path == "/v1/videos/vid-v2-1/content" {
            return (200, "video/mp4".to_string(), FAKE_MP4.to_vec());
        }

        if method == "POST" && path == "/v1/audio/speech" {
            if st.audio_return_json.load(Ordering::SeqCst) {
                return (
                    200,
                    "application/json".to_string(),
                    json!({ "audio_base64": BASE64_STANDARD.encode(FAKE_WAV) })
                        .to_string()
                        .into_bytes(),
                );
            }
            return (200, "audio/mpeg".to_string(), FAKE_MP3.to_vec());
        }

        if method == "POST" && path == "/v1/3d/generations" {
            st.polls_3d.store(0, Ordering::SeqCst);
            return (
                200,
                "application/json".to_string(),
                json!({ "task_id": "mesh-task-7" }).to_string().into_bytes(),
            );
        }

        if method == "GET" && path == "/v1/3d/mesh-task-7" {
            let p = st.polls_3d.fetch_add(1, Ordering::SeqCst);
            if p == 0 {
                return (
                    200,
                    "application/json".to_string(),
                    json!({ "status": "running" }).to_string().into_bytes(),
                );
            }
            return (
                200,
                "application/json".to_string(),
                json!({
                    "status": "succeeded",
                    "model_url": format!("{cdn_base}/assets/mesh.glb")
                })
                .to_string()
                .into_bytes(),
            );
        }

        if method == "POST" && path == "/v1/avatar/lipsync" {
            return (200, "video/mp4".to_string(), FAKE_MP4.to_vec());
        }

        (404, "text/plain".to_string(), b"not found".to_vec())
    });

    let tmp = TempDir::new().unwrap();
    let work_dir = tmp.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();
    write_grok_config(tmp.path(), &gateway.base_url);

    let sample_img = tmp.path().join("ref.png");
    let sample_end_img = tmp.path().join("end.jpg");
    let sample_vid = tmp.path().join("clip.mp4");
    let sample_wav = tmp.path().join("voice.wav");
    fs::write(&sample_img, TINY_PNG).unwrap();
    fs::write(&sample_end_img, TINY_JPEG).unwrap();
    fs::write(&sample_vid, FAKE_MP4).unwrap();
    fs::write(&sample_wav, FAKE_WAV).unwrap();

    let mut child = Command::new(bin_path())
        .env("TM_MEDIA_LEGACY_TOOLS", "1")
        .current_dir(&work_dir)
        .env("TM_MEDIA_HOME", tmp.path())
        .env("TM_MEDIA_POLL_INTERVAL_MS", "20")
        .env("TM_MEDIA_MAX_WAIT_SECS", "5")
        .env("TM_MEDIA_API_KEY", TEST_SECRET)
        .env("TM_MEDIA_GATEWAY_URL", &gateway.base_url)
        .env_remove("TM_MEDIA_SITE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tm-media");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. list_media_models: all kinds (image, video, audio, 3d, future custom 'avatar') + operation filter
    let (err, text) = call_tool(&mut stdin, &mut stdout, 1, "list_media_models", json!({}));
    assert!(!err, "{text}");
    let all: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(all["count"], 6);
    assert_eq!(all["schemaVersion"], 2);
    assert_eq!(all["allowAudio"], true);
    assert_eq!(all["allow3d"], true);

    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        2,
        "list_media_models",
        json!({ "kind": "avatar" }),
    );
    assert!(!err, "{text}");
    let avatar_list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(avatar_list["count"], 1);
    assert_eq!(avatar_list["models"][0]["model"], "future-avatar-v1");

    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        3,
        "list_media_models",
        json!({ "operation": "video_extend" }),
    );
    assert!(!err, "{text}");
    let ext_list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(ext_list["count"], 1);
    assert_eq!(ext_list["models"][0]["model"], "grok-imagine-video-1.5");

    // 2. generate_image: tiered pricing (2048x2048 -> 2K = 0.12), n=2 -> 0.24, extra_params passthrough, multi output_paths
    let multi_out = tmp.path().join("out/batch.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        4,
        "generate_image",
        json!({
            "prompt": "cyberpunk skyline",
            "size": "2048x2048",
            "n": 2,
            "output_path": multi_out,
            "extra_params": { "seed": 777, "quality": "hd" }
        }),
    );
    assert!(!err, "{text}");
    let img_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(img_meta["model"], "gpt-image-2.6-sunburst");
    assert_eq!(img_meta["estimated_cny"], 0.24);
    let paths = img_meta["output_paths"].as_array().unwrap();
    assert_eq!(paths.len(), 2);
    assert_eq!(img_meta["output_path"], paths[0]);
    assert_eq!(fs::read(paths[0].as_str().unwrap()).unwrap(), TINY_PNG);
    assert_eq!(fs::read(paths[1].as_str().unwrap()).unwrap(), TINY_JPEG);
    {
        let log = state.requests_log.lock().unwrap();
        let (_, path, body) = log.last().unwrap();
        assert_eq!(path, "/v1/images/generations");
        assert_eq!(body["n"], 2);
        assert_eq!(body["seed"], 777);
        assert_eq!(body["quality"], "hd");
    }

    // 3. generate_image with operation=image_upscale routes to endpoints.upscale (/v1/images/upscale)
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        5,
        "generate_image",
        json!({
            "operation": "image_upscale",
            "image_path": sample_img,
            "resolution": "4K"
        }),
    );
    assert!(!err, "{text}");
    let up_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(up_meta["estimated_cny"], 0.25);
    {
        let log = state.requests_log.lock().unwrap();
        let (_, path, body) = log.last().unwrap();
        assert_eq!(path, "/v1/images/upscale");
        assert!(body["image"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
    }

    // 4. generate_video: first/last frame + reference_images + generate_audio + extra_params
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        6,
        "generate_video",
        json!({
            "prompt": "smooth transition",
            "image_path": sample_img,
            "end_image_path": sample_end_img,
            "reference_image_paths": [sample_img],
            "generate_audio": true,
            "duration": 5,
            "extra_params": { "fps": 24 }
        }),
    );
    assert!(!err, "{text}");
    let flf_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(flf_meta["model"], "seedance-2.0");
    assert_eq!(flf_meta["operation"], "first_last_frame_to_video");
    {
        let log = state.requests_log.lock().unwrap();
        let (_, path, body) = log
            .iter()
            .rev()
            .find(|(m, _, _)| m == "POST")
            .unwrap();
        assert_eq!(path, "/v1/videos/generations");
        assert!(body["image"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
        assert!(body["end_image"]["url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
        assert_eq!(body["reference_images"].as_array().unwrap().len(), 1);
        assert_eq!(body["generate_audio"], true);
        assert_eq!(body["fps"], 24);
    }

    // 5. generate_video: video_to_video auto-selects model supporting video_to_video & routes to /v1/videos/edits with video.url
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        7,
        "generate_video",
        json!({
            "prompt": "turn into watercolor anime",
            "video_path": sample_vid,
            "duration": 4
        }),
    );
    assert!(!err, "{text}");
    let v2v_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v2v_meta["model"], "grok-imagine-video-1.5");
    assert_eq!(v2v_meta["operation"], "video_to_video");
    {
        let log = state.requests_log.lock().unwrap();
        let (_, path, body) = log
            .iter()
            .rev()
            .find(|(m, _, _)| m == "POST")
            .unwrap();
        assert_eq!(path, "/v1/videos/edits");
        assert!(body["video"]["url"].as_str().unwrap().starts_with("data:video/mp4;base64,"));
    }

    // 6. generate_video: video_extend routes to /v1/videos/extensions with video.url (prompt optional)
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        8,
        "generate_video",
        json!({
            "operation": "video_extend",
            "video_path": sample_vid,
            "duration": 5
        }),
    );
    assert!(!err, "{text}");
    let vext_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(vext_meta["model"], "grok-imagine-video-1.5");
    assert_eq!(vext_meta["operation"], "video_extend");
    {
        let log = state.requests_log.lock().unwrap();
        let (_, path, body) = log
            .iter()
            .rev()
            .find(|(m, _, _)| m == "POST")
            .unwrap();
        assert_eq!(path, "/v1/videos/extensions");
        assert!(body["video"]["url"].as_str().unwrap().starts_with("data:video/mp4;base64,"));
    }

    // 7. generate_audio: direct binary MP3 stream + per_100_chars estimate (120 chars -> 2 * 0.02 = 0.04)
    let long_text = "a".repeat(120);
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        9,
        "generate_audio",
        json!({
            "text": long_text,
            "voice": "nova",
            "speed": 1.1,
            "response_format": "mp3"
        }),
    );
    assert!(!err, "{text}");
    let mp3_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(mp3_meta["model"], "elevenlabs-multilingual-v2");
    assert_eq!(mp3_meta["detected_extension"], "mp3");
    assert_eq!(mp3_meta["mime_type"], "audio/mpeg");
    assert_eq!(mp3_meta["estimated_cny"], 0.04);
    let mp3_path = Path::new(mp3_meta["output_path"].as_str().unwrap());
    assert_eq!(mp3_path.extension().and_then(|s| s.to_str()), Some("mp3"));
    assert_eq!(fs::read(mp3_path).unwrap(), FAKE_MP3);

    // 8. generate_audio: JSON audio_base64 response returning WAV magic -> .wav
    state.audio_return_json.store(true, Ordering::SeqCst);
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        10,
        "generate_audio",
        json!({ "text": "hello wav" }),
    );
    assert!(!err, "{text}");
    let wav_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(wav_meta["detected_extension"], "wav");
    assert_eq!(wav_meta["mime_type"], "audio/wav");
    assert_eq!(fs::read(wav_meta["output_path"].as_str().unwrap()).unwrap(), FAKE_WAV);

    // 9. generate_3d: async polling -> .glb magic detection -> cross-origin CDN download without Bearer auth
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        11,
        "generate_3d",
        json!({
            "prompt": "low-poly ceramic mug",
            "tier": "pbr",
            "format": "glb"
        }),
    );
    assert!(!err, "{text}");
    let glb_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(glb_meta["status"], "done");
    assert_eq!(glb_meta["model"], "tripo-v2.5");
    assert_eq!(glb_meta["estimated_cny"], 2.8);
    assert_eq!(glb_meta["detected_extension"], "glb");
    assert_eq!(glb_meta["mime_type"], "model/gltf-binary");
    let glb_path = Path::new(glb_meta["output_path"].as_str().unwrap());
    assert_eq!(glb_path.extension().and_then(|s| s.to_str()), Some("glb"));
    assert_eq!(fs::read(glb_path).unwrap(), FAKE_GLB);
    assert!(!state.cdn_saw_auth.load(Ordering::SeqCst), "Bearer token leaked to 3D CDN!");
    assert!(
        !state.cdn_saw_mcp_headers.load(Ordering::SeqCst),
        "X-TM-MCP headers leaked to cross-origin 3D CDN!"
    );

    // 10. get_media_task generic async query for 3D task
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        12,
        "generate_3d",
        json!({ "prompt": "async vase", "wait": false }),
    );
    assert!(!err, "{text}");
    let pending_3d: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(pending_3d["status"], "pending");
    assert_eq!(pending_3d["request_id"], "mesh-task-7");

    let glb_task_out = tmp.path().join("out/vase.glb");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        13,
        "get_media_task",
        json!({
            "request_id": "mesh-task-7",
            "model": "tripo-v2.5",
            "kind": "3d",
            "output_path": glb_task_out,
            "wait": true
        }),
    );
    assert!(!err, "{text}");
    let task_done: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(task_done["status"], "done");
    assert_eq!(task_done["detected_extension"], "glb");
    assert_eq!(fs::read(&glb_task_out).unwrap(), FAKE_GLB);

    // 11. invoke_media_model: future custom modality ('avatar' / 'lip_sync') + local_files dot-path injection
    let avatar_out = tmp.path().join("out/avatar.mp4");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        14,
        "invoke_media_model",
        json!({
            "model": "future-avatar-v1",
            "operation": "lip_sync",
            "payload": { "sync_mode": "precise" },
            "local_files": {
                "video.url": sample_vid,
                "audio.url": sample_wav
            },
            "output_path": avatar_out
        }),
    );
    assert!(!err, "{text}");
    let av_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(av_meta["status"], "done");
    assert_eq!(av_meta["kind"], "avatar");
    assert_eq!(av_meta["detected_extension"], "mp4");
    assert_eq!(fs::read(&avatar_out).unwrap(), FAKE_MP4);
    {
        let log = state.requests_log.lock().unwrap();
        let (_, path, body) = log.last().unwrap();
        assert_eq!(path, "/v1/avatar/lipsync");
        assert_eq!(body["model"], "future-avatar-v1");
        assert_eq!(body["sync_mode"], "precise");
        assert!(body["video"]["url"].as_str().unwrap().starts_with("data:video/mp4;base64,"));
        assert!(body["audio"]["url"].as_str().unwrap().starts_with("data:audio/wav;base64,"));
    }

    // Verify X-TM-MCP / X-TM-MCP-Tool / X-TM-MCP-Op telemetry headers across all v2 tools
    {
        let expected_mcp = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
        let hlog = state.headers_log.lock().unwrap();
        // Every business /v1 gateway request MUST carry all 3 telemetry headers.
        assert!(!hlog.is_empty());
        for (m, p, ver, tool, op) in hlog.iter() {
            assert_eq!(
                ver.as_deref(),
                Some(expected_mcp.as_str()),
                "{m} {p} missing/wrong X-TM-MCP"
            );
            assert!(tool.is_some(), "{m} {p} missing X-TM-MCP-Tool");
            assert!(op.is_some(), "{m} {p} missing X-TM-MCP-Op");
        }
        let has = |path: &str, tool: &str, op: &str| {
            hlog.iter().any(|(_, p, _, t, o)| {
                p == path && t.as_deref() == Some(tool) && o.as_deref() == Some(op)
            })
        };
        assert!(has("/v1/images/generations", "generate_image", "text_to_image"));
        assert!(has("/v1/images/upscale", "generate_image", "image_upscale"));
        assert!(has("/v1/videos/generations", "generate_video", "first_last_frame_to_video"));
        assert!(has("/v1/videos/edits", "generate_video", "video_to_video"));
        assert!(has("/v1/videos/extensions", "generate_video", "video_extend"));
        assert!(has("/v1/videos/vid-v2-1", "generate_video", "poll"));
        assert!(has("/v1/videos/vid-v2-1/content", "generate_video", "download"));
        assert!(has("/v1/audio/speech", "generate_audio", "text_to_speech"));
        assert!(has("/v1/3d/generations", "generate_3d", "text_to_3d"));
        assert!(has("/v1/3d/mesh-task-7", "generate_3d", "poll"));
        assert!(has("/v1/3d/mesh-task-7", "get_media_task", "poll"));
        assert!(has("/v1/avatar/lipsync", "invoke_media_model", "lip_sync"));
    }

    // 12. invoke_media_model & get_media_task security: reject external URLs & path traversal with ZERO HTTP calls
    let req_count_before = state.requests_log.lock().unwrap().len();
    for bad_ep in [
        "https://evil.test/steal",
        "http://evil.test/steal",
        "//evil.test/steal",
        "../admin/keys",
        "/v1/../admin",
        "v1/no-leading-slash",
    ] {
        let (err, text) = call_tool(
            &mut stdin,
            &mut stdout,
            15,
            "invoke_media_model",
            json!({
                "model": "future-avatar-v1",
                "endpoint": bad_ep,
                "payload": {}
            }),
        );
        assert!(err, "expected error for unsafe endpoint '{bad_ep}', got: {text}");
    }
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        16,
        "get_media_task",
        json!({
            "request_id": "mesh-task-7",
            "status_endpoint": "https://evil.test/{request_id}"
        }),
    );
    assert!(err, "expected error for unsafe status_endpoint, got: {text}");
    assert_eq!(
        state.requests_log.lock().unwrap().len(),
        req_count_before,
        "unsafe endpoints must be blocked before making any network request"
    );

    // 13. Policy switches allowAudio=false and allow3d=false
    state.allow_audio.store(false, Ordering::SeqCst);
    state.allow_3d.store(false, Ordering::SeqCst);
    let (err, _) = call_tool(&mut stdin, &mut stdout, 17, "list_media_models", json!({ "refresh": true }));
    assert!(!err);
    let (err, text) = call_tool(&mut stdin, &mut stdout, 18, "generate_audio", json!({ "text": "blocked" }));
    assert!(err);
    assert!(text.contains("allowAudio=false"), "{text}");
    let (err, text) = call_tool(&mut stdin, &mut stdout, 19, "generate_3d", json!({ "prompt": "blocked" }));
    assert!(err);
    assert!(text.contains("allow3d=false"), "{text}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn image_format_detection_auto_extension_and_user_agent_e2e() {
    let seen_user_agents: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let return_webp = Arc::new(AtomicBool::new(false));
    let uas_bg = seen_user_agents.clone();
    let webp_bg = return_webp.clone();

    let gateway = spawn_mock_server(move |method, path, headers, _body| {
        if let Some(ua) = headers.get("user-agent") {
            uas_bg.lock().unwrap().push(ua.clone());
        }
        if method == "GET" && path == "/api/media-pricing" {
            let payload = json!({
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
            });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        if method == "POST" && (path == "/v1/images/generations" || path == "/v1/images/edits") {
            let raw = if webp_bg.load(Ordering::SeqCst) {
                TINY_WEBP
            } else {
                TINY_JPEG
            };
            let b64 = BASE64_STANDARD.encode(raw);
            let payload = json!({ "data": [{ "b64_json": b64 }] });
            return (
                200,
                "application/json".to_string(),
                payload.to_string().into_bytes(),
            );
        }

        (404, "text/plain".to_string(), b"not found".to_vec())
    });

    let tmp = TempDir::new().unwrap();
    let work_dir = tmp.path().join("workdir");
    fs::create_dir_all(&work_dir).unwrap();
    let canonical_work_dir = fs::canonicalize(&work_dir).unwrap();
    write_grok_config(tmp.path(), &gateway.base_url);

    let mut child = Command::new(bin_path())
        .env("TM_MEDIA_LEGACY_TOOLS", "1")
        .current_dir(&work_dir)
        .env("TM_MEDIA_HOME", tmp.path())
        .env("TM_MEDIA_API_KEY", TEST_SECRET)
        .env("TM_MEDIA_GATEWAY_URL", &gateway.base_url)
        .env_remove("TM_MEDIA_SITE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tm-media");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. Verify initialize + tools/list carry priority signals and annotations
    let init = send_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }),
    );
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("PRIMARY"));
    assert!(instructions.contains("生图"));

    let tools_list = send_rpc(
        &mut stdin,
        &mut stdout,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    );
    let tools = tools_list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, vec!["list_media_models", "generate_image"]);
    for tool in tools {
        assert!(tool["description"].as_str().unwrap().starts_with("[PRIMARY]"));
        assert!(tool["annotations"].is_object());
    }

    // 2. generate_image with output_path=None auto-selects .jpg extension for JPEG bytes
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        3,
        "generate_image",
        json!({ "prompt": "a golden sunrise" }),
    );
    assert!(!err, "{text}");
    let auto_gen: Value = serde_json::from_str(&text).unwrap();
    let auto_gen_path = Path::new(auto_gen["output_path"].as_str().unwrap());
    assert_eq!(auto_gen["mime_type"], "image/jpeg");
    assert_eq!(auto_gen["detected_extension"], "jpg");
    assert!(auto_gen["file_url"].as_str().unwrap().starts_with("file://"));
    assert!(auto_gen["markdown"].as_str().unwrap().starts_with("!["));
    assert!(auto_gen["display_hint"].as_str().unwrap().contains("markdown"));
    assert_eq!(auto_gen_path.extension().and_then(|s| s.to_str()), Some("jpg"));
    assert!(
        fs::canonicalize(auto_gen_path)
            .unwrap()
            .starts_with(&canonical_work_dir)
    );
    assert_eq!(fs::read(auto_gen_path).unwrap(), TINY_JPEG);

    // 3. generate_image with explicit output_path keeps caller's path but reports real JPEG format
    let explicit_png = work_dir.join("explicit-caller.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        4,
        "generate_image",
        json!({ "prompt": "keep path", "output_path": explicit_png }),
    );
    assert!(!err, "{text}");
    let explicit_gen: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        explicit_gen["output_path"],
        explicit_png.to_string_lossy().as_ref()
    );
    assert_eq!(explicit_gen["mime_type"], "image/jpeg");
    assert_eq!(explicit_gen["detected_extension"], "jpg");
    assert_eq!(fs::read(&explicit_png).unwrap(), TINY_JPEG);

    // 4. edit_image with output_path=None auto-selects .jpg extension for JPEG bytes
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        5,
        "edit_image",
        json!({ "image_path": auto_gen_path, "prompt": "warmer tone" }),
    );
    assert!(!err, "{text}");
    let auto_edit: Value = serde_json::from_str(&text).unwrap();
    let auto_edit_path = Path::new(auto_edit["output_path"].as_str().unwrap());
    assert_eq!(auto_edit["mime_type"], "image/jpeg");
    assert_eq!(auto_edit["detected_extension"], "jpg");
    assert_eq!(auto_edit_path.extension().and_then(|s| s.to_str()), Some("jpg"));
    assert_eq!(fs::read(auto_edit_path).unwrap(), TINY_JPEG);

    // 5. edit_image returning WebP with explicit output_path keeps path and reports image/webp
    return_webp.store(true, Ordering::SeqCst);
    let explicit_edit = work_dir.join("edited-explicit.png");
    let (err, text) = call_tool(
        &mut stdin,
        &mut stdout,
        6,
        "edit_image",
        json!({
            "image_path": auto_gen_path,
            "prompt": "make it crisp",
            "output_path": explicit_edit
        }),
    );
    assert!(!err, "{text}");
    let explicit_edit_meta: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        explicit_edit_meta["output_path"],
        explicit_edit.to_string_lossy().as_ref()
    );
    assert_eq!(explicit_edit_meta["mime_type"], "image/webp");
    assert_eq!(explicit_edit_meta["detected_extension"], "webp");
    assert_eq!(fs::read(&explicit_edit).unwrap(), TINY_WEBP);

    // 6. Verify User-Agent was set on outbound requests
    let expected_ua = format!("tm-media/{}", env!("CARGO_PKG_VERSION"));
    let uas = seen_user_agents.lock().unwrap();
    assert!(!uas.is_empty(), "expected HTTP requests to carry User-Agent");
    assert!(
        uas.iter().all(|ua| ua == &expected_ua),
        "unexpected User-Agent headers: {uas:?}, expected {expected_ua}"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[path = "mcp_e2e/compact.rs"]
mod compact;
#[path = "mcp_e2e/v2.rs"]
mod v2;
