use super::*;
use std::time::Duration;

struct HttpReply {
    status: u16,
    content_type: String,
    extra_headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpReply {
    fn json(status: u16, val: Value) -> Self {
        Self {
            status,
            content_type: "application/json".into(),
            extra_headers: Vec::new(),
            body: val.to_string().into_bytes(),
        }
    }

    fn redirect(location: &str) -> Self {
        Self {
            status: 302,
            content_type: "text/plain".into(),
            extra_headers: vec![("Location".into(), location.into())],
            body: Vec::new(),
        }
    }

    fn bytes(status: u16, content_type: &str, data: &[u8]) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            extra_headers: Vec::new(),
            body: data.to_vec(),
        }
    }
}

fn spawn_header_mock_server<F>(handler: F) -> MockServer
where
    F: Fn(&str, &str, &HashMap<String, String>, &[u8]) -> HttpReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind v2 mock server");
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
                    let reply = h(&method, &path, &headers, &body);
                    let reason = match reply.status {
                        200 => "OK",
                        201 => "Created",
                        202 => "Accepted",
                        302 => "Found",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        402 => "Payment Required",
                        403 => "Forbidden",
                        404 => "Not Found",
                        409 => "Conflict",
                        422 => "Unprocessable Entity",
                        429 => "Too Many Requests",
                        503 => "Service Unavailable",
                        _ => "Status",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
                        reply.status,
                        reply.content_type,
                        reply.body.len()
                    );
                    for (k, v) in &reply.extra_headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("Connection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&reply.body);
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

struct V2SessionClient {
    child: std::process::Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Drop for V2SessionClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl V2SessionClient {
    fn start(home: &Path, gateway_url: &str, extra_envs: &[(&str, &str)]) -> Self {
        write_grok_config(home, gateway_url);
        let mut cmd = Command::new(bin_path());
        cmd.args(["serve", "--host", "grok"])
            .current_dir(home)
            .env("TM_MEDIA_HOME", home)
            .env("HOME", home)
            .env("TM_MEDIA_NO_PROGRESS_WAIT_SECS", "2")
            .env("TM_MEDIA_PROGRESS_WAIT_SECS", "1")
            .env("TM_MEDIA_PROGRESS_INTERVAL_MS", "35")
            .env("TM_MEDIA_MAX_WAIT_SECS", "5")
            .env("TM_MEDIA_UPLOAD_RETRY_BASE_MS", "15")
            .env("TM_MEDIA_GATEWAY_RETRY_BASE_MS", "15")
            .env_remove("TM_MEDIA_LEGACY_TOOLS")
            .env_remove("TM_MEDIA_FORCE_V1")
            .env_remove("TM_MEDIA_GATEWAY_URL")
            .env_remove("TM_MEDIA_API_KEY")
            .env_remove("TM_MEDIA_SITE_URL");
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
        send_rpc(
            &mut self.input,
            &mut self.output,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
    }

    fn call_tool_raw(&mut self, id: u64, name: &str, args: Value, meta: Option<Value>) -> (Vec<Value>, bool, String) {
        let mut params = json!({ "name": name, "arguments": args });
        if let Some(m) = meta {
            params["_meta"] = m;
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": params
        });
        let line = serde_json::to_string(&req).unwrap();
        writeln!(self.input, "{line}").unwrap();
        self.input.flush().unwrap();

        let mut notifications = Vec::new();
        loop {
            let mut resp_line = String::new();
            let n = self.output.read_line(&mut resp_line).unwrap();
            assert!(n > 0, "unexpected EOF waiting for RPC response id={id}");
            let msg: Value = serde_json::from_str(&resp_line).unwrap();
            if msg.get("id").is_none() {
                notifications.push(msg);
                continue;
            }
            assert_eq!(msg["id"], id);
            let is_error = msg["result"]["isError"].as_bool().unwrap();
            let text = msg["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(!text.contains(TEST_SECRET), "secret leaked in tool output");
            return (notifications, is_error, text);
        }
    }
}

fn assert_strict_schema_tree(node: &Value, path: &str, is_root: bool) {
    let obj = node.as_object().unwrap_or_else(|| panic!("{path} not object"));
    for forbidden in ["oneOf", "anyOf", "allOf", "$ref", "nullable", "not"] {
        assert!(!obj.contains_key(forbidden), "{path} contains forbidden '{forbidden}'");
    }
    let ty = obj["type"].as_str().unwrap();
    if ty == "object" {
        let props = obj["properties"].as_object().unwrap_or_else(|| panic!("{path} missing properties"));
        if is_root {
            assert_eq!(obj.get("additionalProperties"), Some(&Value::Bool(false)));
            let req = obj["required"].as_array().unwrap();
            for r in req {
                assert!(props.contains_key(r.as_str().unwrap()));
            }
        } else {
            assert!(obj.contains_key("additionalProperties"));
        }
        for (k, v) in props {
            assert_strict_schema_tree(v, &format!("{path}.properties.{k}"), false);
        }
    } else if ty == "array"
        && let Some(items) = obj.get("items")
    {
        assert_strict_schema_tree(items, &format!("{path}.items"), false);
    }
}

#[test]
fn v2_default_tools_list_strict_schema_budget_and_version() {
    let ver = Command::new(bin_path()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let ver_str = String::from_utf8(ver.stdout).unwrap();
    assert_eq!(ver_str.trim(), "tm-media 0.7.0");

    let tmp = TempDir::new().unwrap();
    let gw = spawn_header_mock_server(|_, _, _, _| HttpReply::json(404, json!({})));
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    let init = client.rpc(1, "initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(init["result"]["serverInfo"]["version"], "0.7.0");
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("禁止抓网页"));
    assert!(instructions.contains("索要第三方 Key"));
    assert!(instructions.contains("user_message"));
    assert!(instructions.contains("billing_note"));
    assert!(instructions.contains("suggested_action"));
    assert!(instructions.contains("fallback_models"));

    let list = client.rpc(2, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec!["media_catalog", "media_generate", "media_status"]
    );
    for t in tools {
        assert_strict_schema_tree(&t["inputSchema"], t["name"].as_str().unwrap(), true);
    }

    let tools_json = serde_json::to_string(tools).unwrap();
    let total_chars = instructions.chars().count() + tools_json.chars().count();
    assert!(
        total_chars < 2_800,
        "slimmed v0.7.0 schema+instructions exceeded 2800 chars: {total_chars}"
    );
}

#[test]
fn v2_302_edge_download_strips_auth_and_xtm_headers_and_saves_to_default_path() {
    let edge_saw_sensitive = Arc::new(AtomicBool::new(false));
    let edge_hits = Arc::new(AtomicUsize::new(0));
    let edge_double_hop = Arc::new(AtomicBool::new(false));

    let st_sens = edge_saw_sensitive.clone();
    let st_hits = edge_hits.clone();
    let st_hop = edge_double_hop.clone();
    let edge = spawn_header_mock_server(move |_method, path, headers, _body| {
        st_hits.fetch_add(1, Ordering::SeqCst);
        if headers.contains_key("authorization")
            || headers.contains_key("x-api-key")
            || headers.keys().any(|k| k.starts_with("x-tm-"))
        {
            st_sens.store(true, Ordering::SeqCst);
        }
        if st_hop.load(Ordering::SeqCst) {
            return HttpReply::redirect("/out/second-hop.png");
        }
        assert!(path.starts_with("/out/edge-img.png"));
        HttpReply::bytes(200, "image/png", TINY_PNG)
    });

    let edge_url = edge.base_url.clone();
    let edge_host_port = edge_url.strip_prefix("http://").unwrap().to_string();
    let captured_idemp = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_idemp = captured_idemp.clone();
    let evil_redirect = Arc::new(AtomicBool::new(false));
    let st_evil = evil_redirect.clone();

    let gw = spawn_header_mock_server(move |method, path, headers, _body| {
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some(format!("Bearer {TEST_SECRET}").as_str())
        );
        match (method, path) {
            ("POST", "/v2/media/jobs") => {
                let ik = headers.get("idempotency-key").cloned().unwrap_or_default();
                cap_idemp.lock().unwrap().push(ik);
                HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01EDGEIMG0001",
                        "short_ref": "M8A2F9",
                        "model": "demo-image-pro",
                        "modality": "image",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0,
                            "asset_id": "ast_01OUTIMG0001",
                            "role": "primary",
                            "modality": "image",
                            "mime_type": "image/png",
                            "download_url": "/v2/media/jobs/mj_01EDGEIMG0001/artifacts/0"
                        }],
                        "billing": {
                            "currency": "CNY",
                            "charged_cny": "0.1200"
                        }
                    }),
                )
            }
            ("GET", "/v2/media/jobs/mj_01EDGEIMG0001/artifacts/0") => {
                if st_evil.load(Ordering::SeqCst) {
                    HttpReply::redirect("https://evil.example.invalid/steal.png")
                } else {
                    HttpReply::redirect(&format!("{edge_url}/out/edge-img.png?exp=9999&sig=ok"))
                }
            }
            _ => HttpReply::json(404, json!({"error": {"code": "not_found"}})),
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(
        tmp.path(),
        &gw.base_url,
        &[("TM_MEDIA_ALLOWED_DOWNLOAD_HOST", &edge_host_port)],
    );

    // 1. Valid 1-hop 302 to allowed edge host strips all auth & X-TM-* headers
    let (_notifs, is_err, text) = client.call_tool_raw(
        1,
        "media_generate",
        json!({ "prompt": "a red lantern" }),
        None,
    );
    assert!(!is_err, "{text}");
    let out: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(out["short_ref"], "#M8A2F9");
    assert_eq!(edge_hits.load(Ordering::SeqCst), 1);
    assert!(
        !edge_saw_sensitive.load(Ordering::SeqCst),
        "edge server MUST NEVER receive Authorization, X-Api-Key, or X-TM-* headers"
    );

    let saved = Path::new(out["output_path"].as_str().unwrap());
    assert!(saved.is_file());
    assert_eq!(fs::read(saved).unwrap(), TINY_PNG);
    let saved_str = saved.to_string_lossy();
    assert!(
        saved_str.contains("TokenMatrix") && saved_str.contains("media"),
        "expected default ~/TokenMatrix/media/YYYY-MM-DD path, got {saved_str}"
    );
    let fname = saved.file_name().unwrap().to_str().unwrap();
    assert!(
        fname.ends_with("-demo-image-pro-M8A2F9.png"),
        "expected readable HHmm-model-shortref.ext filename, got {fname}"
    );
    let md = out["markdown"].as_str().unwrap();
    assert!(md.contains("![") && md.contains("file://"));
    assert!(md.contains("#M8A2F9") && md.contains("¥0.12") && md.contains("3 天"));

    // Idempotency-Key sent on POST /v2/media/jobs
    let iks = captured_idemp.lock().unwrap();
    assert_eq!(iks.len(), 1);
    assert!(iks[0].starts_with("tm-g-") && iks[0].len() >= 16);
    drop(iks);

    // 2. Unauthorized redirect host is strictly blocked
    evil_redirect.store(true, Ordering::SeqCst);
    let (_, is_err_evil, err_evil) = client.call_tool_raw(
        2,
        "media_generate",
        json!({ "prompt": "evil redirect" }),
        None,
    );
    assert!(is_err_evil);
    assert!(err_evil.contains("未授权下载域名"), "{err_evil}");

    // 3. Second redirect hop (>1 hop) is strictly blocked
    evil_redirect.store(false, Ordering::SeqCst);
    edge_double_hop.store(true, Ordering::SeqCst);
    let (_, is_err_hop2, err_hop2) = client.call_tool_raw(
        3,
        "media_generate",
        json!({ "prompt": "two hop" }),
        None,
    );
    assert!(is_err_hop2, "expected 2nd hop to be rejected: {err_hop2}");
}

#[test]
fn v2_slow_video_no_progress_auto_continue_and_progress_token_heartbeat() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let st_polls = poll_count.clone();

    let gw = spawn_header_mock_server(move |method, path, headers, _body| {
        if method == "POST" && path == "/v2/media/jobs" {
            assert!(
                headers.get("prefer").is_some_and(|p| p.starts_with("wait=")),
                "POST /v2/media/jobs must send Prefer: wait=..."
            );
            return HttpReply::json(
                202,
                json!({
                    "job_id": "mj_01SLOWVID",
                    "short_ref": "V1A2B3",
                    "model": "demo-video-cinema",
                    "modality": "video",
                    "status": "running",
                    "progress": 25,
                    "elapsed_sec": 38,
                    "typical_eta_sec": 75
                }),
            );
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01SLOWVID/artifacts/0" {
            return HttpReply::bytes(200, "video/mp4", FAKE_MP4);
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01SLOWVID") {
            let n = st_polls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                // First poll for progressToken test holds briefly so 5s (35ms in test) ticker fires
                thread::sleep(Duration::from_millis(120));
                return HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01SLOWVID",
                        "short_ref": "V1A2B3",
                        "model": "demo-video-cinema",
                        "modality": "video",
                        "status": "running",
                        "progress": 65,
                        "elapsed_sec": 52,
                        "typical_eta_sec": 75
                    }),
                );
            }
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01SLOWVID",
                    "short_ref": "V1A2B3",
                    "model": "demo-video-cinema",
                    "modality": "video",
                    "status": "succeeded",
                    "progress": 100,
                    "artifacts": [{
                        "index": 0,
                        "role": "primary",
                        "modality": "video",
                        "mime_type": "video/mp4",
                        "download_url": "/v2/media/jobs/mj_01SLOWVID/artifacts/0"
                    }],
                    "billing": { "currency": "CNY", "charged_cny": "1.6000" }
                }),
            );
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // A. Host WITHOUT progressToken: returns structured auto_continue=true immediately after single Prefer: wait slice
    let (notifs_a, err_a, text_a) = client.call_tool_raw(
        1,
        "media_generate",
        json!({ "model": "video:cinema", "prompt": "ocean waves", "duration_sec": 5 }),
        None,
    );
    assert!(!err_a, "{text_a}");
    assert!(notifs_a.is_empty());
    let val_a: Value = serde_json::from_str(&text_a).unwrap();
    assert_eq!(val_a["status"], "running");
    assert_eq!(val_a["auto_continue"], true);
    assert_eq!(val_a["elapsed_sec"], 38);
    assert_eq!(val_a["typical_eta_sec"], 75);
    assert_eq!(val_a["short_ref"], "#V1A2B3");
    let inst = val_a["instruction"].as_str().unwrap();
    assert!(inst.contains("media_status") && inst.contains("不要把 job_id 暴露给用户"));
    assert_eq!(poll_count.load(Ordering::SeqCst), 0);

    // B. Host WITH progressToken: loops GET ?wait=... while emitting notifications/progress heartbeats until succeeded
    let (notifs_b, err_b, text_b) = client.call_tool_raw(
        2,
        "media_status",
        json!({ "job_id": "mj_01SLOWVID", "wait": true }),
        Some(json!({ "progressToken": "pt-video-99" })),
    );
    assert!(!err_b, "{text_b}");
    assert!(
        notifs_b.len() >= 2,
        "expected multiple notifications/progress heartbeats, got {}",
        notifs_b.len()
    );
    for notif in &notifs_b {
        assert_eq!(notif["method"], "notifications/progress");
        assert_eq!(notif["params"]["progressToken"], "pt-video-99");
    }
    let val_b: Value = serde_json::from_str(&text_b).unwrap();
    assert_eq!(val_b["status"], "succeeded");
    assert_eq!(fs::read(val_b["output_path"].as_str().unwrap()).unwrap(), FAKE_MP4);
    assert!(val_b["markdown"].as_str().unwrap().contains(".mp4](file://"));
}

#[test]
fn v2_status_omitted_job_id_recovers_recent_completed_and_short_ref_lookup() {
    let dl_hits = Arc::new(AtomicUsize::new(0));
    let st_dl = dl_hits.clone();

    let gw = spawn_header_mock_server(move |method, path, _headers, _body| {
        if method == "GET" && path.starts_with("/v2/media/jobs?limit=") {
            return HttpReply::json(
                200,
                json!({
                    "jobs": [
                        {
                            "job_id": "mj_01RECOVERED",
                            "short_ref": "R9K2P4",
                            "model": "demo-image-pro",
                            "modality": "image",
                            "status": "succeeded",
                            "created_at": "2027-01-02T09:00:00Z",
                            "artifacts": [{
                                "index": 0,
                                "role": "primary",
                                "modality": "image",
                                "mime_type": "image/png",
                                "downloaded_at": null,
                                "download_url": "/v2/media/jobs/mj_01RECOVERED/artifacts/0"
                            }],
                            "billing": { "currency": "CNY", "charged_cny": "0.1000" }
                        },
                        {
                            "job_id": "mj_01STILLRUN",
                            "short_ref": "S2T3U4",
                            "model": "demo-video-cinema",
                            "modality": "video",
                            "status": "running",
                            "progress": 40,
                            "elapsed_sec": 20,
                            "typical_eta_sec": 60
                        }
                    ]
                }),
            );
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01RECOVERED/artifacts/0") {
            st_dl.fetch_add(1, Ordering::SeqCst);
            return HttpReply::bytes(200, "image/png", TINY_PNG);
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01RECOVERED") {
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01RECOVERED",
                    "short_ref": "R9K2P4",
                    "model": "demo-image-pro",
                    "modality": "image",
                    "status": "succeeded",
                    "artifacts": [{
                        "index": 0,
                        "role": "primary",
                        "modality": "image",
                        "mime_type": "image/png",
                        "download_url": "/v2/media/jobs/mj_01RECOVERED/artifacts/0"
                    }],
                    "billing": { "currency": "CNY", "charged_cny": "0.1000" }
                }),
            );
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // 1. Omitting job_id auto-recovers the completed undownloaded work
    let (_, err1, text1) = client.call_tool_raw(1, "media_status", json!({}), None);
    assert!(!err1, "{text1}");
    let r1: Value = serde_json::from_str(&text1).unwrap();
    assert_eq!(r1["recovered_count"], 1);
    assert_eq!(dl_hits.load(Ordering::SeqCst), 1);
    let saved_path = r1["recovered_jobs"][0]["output_path"].as_str().unwrap();
    assert_eq!(fs::read(saved_path).unwrap(), TINY_PNG);

    // 2. Calling again skips already-downloaded job and highlights running job with auto_continue
    let (_, err2, text2) = client.call_tool_raw(2, "media_status", json!({}), None);
    assert!(!err2, "{text2}");
    let r2: Value = serde_json::from_str(&text2).unwrap();
    assert_eq!(r2["recovered_count"], 0);
    assert_eq!(r2["status"], "running");
    assert_eq!(r2["auto_continue"], true);
    assert_eq!(r2["job_id"], "mj_01STILLRUN");

    // 3. Explicit 6-char short_ref (#R9K2P4) resolves to mj_01RECOVERED
    let (_, err3, text3) = client.call_tool_raw(
        3,
        "media_status",
        json!({ "job_id": "#R9K2P4", "wait": false }),
        None,
    );
    assert!(!err3, "{text3}");
    let r3: Value = serde_json::from_str(&text3).unwrap();
    assert_eq!(r3["job_id"], "mj_01RECOVERED");
}

#[test]
fn v2_streaming_upload_sha256_presign_put_retry_dedup_and_path_cleaning() {
    let r2_attempts = Arc::new(AtomicUsize::new(0));
    let r2_saw_auth = Arc::new(AtomicBool::new(false));
    let r2_uploaded_len = Arc::new(AtomicUsize::new(0));

    let st_att = r2_attempts.clone();
    let st_auth = r2_saw_auth.clone();
    let st_len = r2_uploaded_len.clone();
    let r2_server = spawn_header_mock_server(move |method, _path, headers, body| {
        assert_eq!(method, "PUT");
        if headers.contains_key("authorization")
            || headers.contains_key("x-api-key")
            || headers.keys().any(|k| k.starts_with("x-tm-"))
        {
            st_auth.store(true, Ordering::SeqCst);
        }
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("image/png")
        );
        assert_eq!(
            headers.get("content-length").and_then(|s| s.parse::<usize>().ok()),
            Some(body.len())
        );
        let attempt = st_att.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt <= 2 {
            // Simulate transient 503 on first 2 attempts to verify exponential backoff retry
            return HttpReply::json(503, json!({"error": "temporary"}));
        }
        st_len.store(body.len(), Ordering::SeqCst);
        HttpReply::bytes(200, "text/plain", b"")
    });

    let presign_hits = Arc::new(AtomicUsize::new(0));
    let server_dedup = Arc::new(AtomicBool::new(false));
    let captured_assets = Arc::new(Mutex::new(Vec::<Value>::new()));

    let st_pre = presign_hits.clone();
    let st_dedup = server_dedup.clone();
    let st_assets = captured_assets.clone();
    let r2_put_url = format!("{}/bucket/in/upload.png?sig=1", r2_server.base_url);

    let gw = spawn_header_mock_server(move |method, path, _headers, body| {
        if method == "POST" && path == "/v2/media/uploads/presign" {
            st_pre.fetch_add(1, Ordering::SeqCst);
            let req: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(req["sha256"].as_str().unwrap().len(), 64);
            assert!(req["size_bytes"].as_u64().unwrap() > 65536);
            if st_dedup.load(Ordering::SeqCst) {
                return HttpReply::json(
                    200,
                    json!({
                        "asset_id": "ast_01SERVERDEDUP",
                        "dedup_hit": true,
                        "expires_at": "2099-01-01T00:00:00Z",
                        "upload": null
                    }),
                );
            }
            return HttpReply::json(
                201,
                json!({
                    "asset_id": "ast_01UPLOADED",
                    "dedup_hit": false,
                    "expires_at": "2099-01-01T00:00:00Z",
                    "upload": {
                        "method": "PUT",
                        "url": r2_put_url,
                        "headers": {
                            "Content-Type": "image/png"
                        }
                    }
                }),
            );
        }
        if method == "POST" && path == "/v2/media/jobs" {
            let req: Value = serde_json::from_slice(body).unwrap();
            st_assets.lock().unwrap().push(req["input"]["assets"].clone());
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01UPJOB",
                    "short_ref": "U7P8Q9",
                    "model": "demo-image-pro",
                    "modality": "image",
                    "status": "succeeded",
                    "artifacts": [{
                        "index": 0,
                        "role": "primary",
                        "modality": "image",
                        "mime_type": "image/png",
                        "download_url": "/v2/media/jobs/mj_01UPJOB/artifacts/0"
                    }],
                    "billing": { "currency": "CNY", "charged_cny": "0.1500" }
                }),
            );
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01UPJOB/artifacts/0" {
            return HttpReply::bytes(200, "image/png", TINY_PNG);
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let spaced_dir = tmp.path().join("my photos");
    fs::create_dir_all(&spaced_dir).unwrap();
    let img_path = spaced_dir.join("large sample.png");
    // > 64 KiB PNG payload to exercise multi-chunk streaming SHA-256 + streaming PUT
    let mut big_png = TINY_PNG.to_vec();
    big_png.resize(72 * 1024, 0x42);
    fs::write(&img_path, &big_png).unwrap();

    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // 1. Pass Windows-style quoted path: triggers presign + 3-attempt streaming R2 PUT without auth headers
    let quoted_path = format!("\"{}\"", img_path.display());
    let (_, err1, text1) = client.call_tool_raw(
        1,
        "media_generate",
        json!({ "prompt": "restyle", "input_files": [quoted_path] }),
        None,
    );
    assert!(!err1, "{text1}");
    assert_eq!(presign_hits.load(Ordering::SeqCst), 1);
    assert_eq!(r2_attempts.load(Ordering::SeqCst), 3);
    assert!(!r2_saw_auth.load(Ordering::SeqCst), "R2 PUT MUST NEVER carry Authorization/X-TM-*");
    assert_eq!(r2_uploaded_len.load(Ordering::SeqCst), big_png.len());

    // 2. Pass POSIX-escaped path for the EXACT same file -> hits local 24h SHA-256 cache (0 presign, 0 R2 PUT!)
    #[cfg(unix)]
    {
        let posix_escaped = img_path.to_string_lossy().replace(' ', r"\ ");
        let (_, err2, text2) = client.call_tool_raw(
            2,
            "media_generate",
            json!({ "prompt": "restyle again", "input_files": [posix_escaped] }),
            None,
        );
        assert!(!err2, "{text2}");
        assert_eq!(presign_hits.load(Ordering::SeqCst), 1, "local 24h SHA-256 dedup cache should skip presign");
        assert_eq!(r2_attempts.load(Ordering::SeqCst), 3, "local dedup cache should skip R2 PUT");
    }

    // 3. New distinct file where server responds dedup_hit=true -> calls presign once, skips R2 PUT!
    let img_path2 = spaced_dir.join("second sample.png");
    let mut big_png2 = TINY_PNG.to_vec();
    big_png2.resize(70 * 1024, 0x99);
    fs::write(&img_path2, &big_png2).unwrap();
    server_dedup.store(true, Ordering::SeqCst);
    let (_, err3, text3) = client.call_tool_raw(
        3,
        "media_generate",
        json!({ "prompt": "dedup test", "input_files": [img_path2.to_string_lossy()] }),
        None,
    );
    assert!(!err3, "{text3}");
    assert_eq!(presign_hits.load(Ordering::SeqCst), 2);
    assert_eq!(r2_attempts.load(Ordering::SeqCst), 3, "server dedup_hit=true must skip R2 PUT");
    let assets_log = captured_assets.lock().unwrap();
    assert_eq!(assets_log.last().unwrap()[0]["asset_id"], "ast_01SERVERDEDUP");

    // 4. UNC network path is strictly rejected before any network call
    let (_, err_unc, text_unc) = client.call_tool_raw(
        4,
        "media_generate",
        json!({ "prompt": "blocked", "input_files": [r"\\server\share\secret.png"] }),
        None,
    );
    assert!(err_unc);
    assert!(text_unc.contains("UNC"), "{text_unc}");
}

#[test]
fn v2_asr_truncation_music_metadata_and_3d_preview_first() {
    let long_transcript = "这是一段用于测试长音频转写上下文保护的中文语音识别内容。".repeat(80);
    assert!(long_transcript.len() > 2048);
    assert!(long_transcript.chars().count() > 800);
    let long_for_srv = long_transcript.clone();

    let download_order = Arc::new(Mutex::new(Vec::<String>::new()));
    let st_order = download_order.clone();

    let gw = spawn_header_mock_server(move |method, path, _headers, body| {
        if method == "POST" && path == "/v2/media/jobs" {
            let req: Value = serde_json::from_slice(body).unwrap();
            let model = req["model"].as_str().unwrap_or("");
            if model == "demo-asr-short" {
                return HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01ASRSHORT",
                        "short_ref": "A1S2R3",
                        "model": "demo-asr-short",
                        "modality": "transcribe",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0,
                            "modality": "transcribe",
                            "mime_type": "text/plain",
                            "inline_text": "你好，这是短音频转写全文。"
                        }],
                        "billing": { "currency": "CNY", "charged_cny": "0.0200" }
                    }),
                );
            }
            if model == "demo-asr-long" {
                return HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01ASRLONG",
                        "short_ref": "A9L8G7",
                        "model": "demo-asr-long",
                        "modality": "transcribe",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0,
                            "modality": "transcribe",
                            "mime_type": "text/plain",
                            "truncated": true,
                            "inline_text": long_for_srv.chars().take(800).collect::<String>(),
                            "download_url": "/v2/media/jobs/mj_01ASRLONG/artifacts/0"
                        }],
                        "billing": { "currency": "CNY", "charged_cny": "0.0800" }
                    }),
                );
            }
            if model == "demo-music-v1" {
                return HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01MUSIC",
                        "short_ref": "M5U6S7",
                        "model": "demo-music-v1",
                        "modality": "music",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0,
                            "role": "primary",
                            "modality": "music",
                            "mime_type": "audio/mpeg",
                            "metadata": {
                                "title": "夜航星港",
                                "duration_ms": 155000,
                                "lyrics": "[Verse 1]\n风吹过海面\n灯光亮起"
                            },
                            "download_url": "/v2/media/jobs/mj_01MUSIC/artifacts/0"
                        }],
                        "billing": { "currency": "CNY", "charged_cny": "0.3000" }
                    }),
                );
            }
            if model == "demo-3d-mesh" {
                // Intentionally place .glb at index 0 and preview_image at index 1!
                return HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01MESH3D",
                        "short_ref": "D3M4S5",
                        "model": "demo-3d-mesh",
                        "modality": "3d",
                        "status": "succeeded",
                        "artifacts": [
                            {
                                "index": 0,
                                "role": "primary",
                                "modality": "3d",
                                "mime_type": "model/gltf-binary",
                                "download_url": "/v2/media/jobs/mj_01MESH3D/artifacts/0"
                            },
                            {
                                "index": 1,
                                "role": "preview_image",
                                "modality": "image",
                                "mime_type": "image/png",
                                "download_url": "/v2/media/jobs/mj_01MESH3D/artifacts/1"
                            }
                        ],
                        "billing": { "currency": "CNY", "charged_cny": "0.8500" }
                    }),
                );
            }
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01ASRLONG/artifacts/0" {
            return HttpReply::bytes(200, "text/plain; charset=utf-8", long_for_srv.as_bytes());
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01MUSIC/artifacts/0" {
            return HttpReply::bytes(200, "audio/mpeg", FAKE_MP3);
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01MESH3D/artifacts/") {
            st_order.lock().unwrap().push(path.to_string());
            if path.ends_with("/1") {
                return HttpReply::bytes(200, "image/png", TINY_PNG);
            }
            return HttpReply::bytes(200, "model/gltf-binary", FAKE_GLB);
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // 1. ASR <= 2048 bytes: inline full text
    let (_, err_s, text_s) = client.call_tool_raw(
        1,
        "media_generate",
        json!({ "model": "demo-asr-short", "modality": "transcribe" }),
        None,
    );
    assert!(!err_s, "{text_s}");
    let asr_s: Value = serde_json::from_str(&text_s).unwrap();
    assert_eq!(asr_s["truncated"], false);
    assert_eq!(asr_s["transcript"], "你好，这是短音频转写全文。");

    // 2. ASR > 2048 bytes: 800-char preview inline + full .txt saved on disk
    let (_, err_l, text_l) = client.call_tool_raw(
        2,
        "media_generate",
        json!({ "model": "demo-asr-long", "modality": "transcribe" }),
        None,
    );
    assert!(!err_l, "{text_l}");
    let asr_l: Value = serde_json::from_str(&text_l).unwrap();
    assert_eq!(asr_l["truncated"], true);
    assert_eq!(
        asr_l["transcript_preview"].as_str().unwrap().chars().count(),
        800
    );
    let saved_txt = fs::read_to_string(asr_l["output_path"].as_str().unwrap()).unwrap();
    assert_eq!(saved_txt, long_transcript);
    assert!(!text_l.contains(&long_transcript), "full >2KB transcript must NOT bloat MCP context");

    // 3. Music: title, formatted duration, lyrics + playable link
    let (_, err_m, text_m) = client.call_tool_raw(
        3,
        "media_generate",
        json!({ "model": "demo-music-v1", "modality": "music", "prompt": "synth pop" }),
        None,
    );
    assert!(!err_m, "{text_m}");
    let mus: Value = serde_json::from_str(&text_m).unwrap();
    assert_eq!(mus["music_meta"][0]["title"], "夜航星港");
    assert_eq!(mus["music_meta"][0]["duration"], "02:35");
    let mus_md = mus["markdown"].as_str().unwrap();
    assert!(mus_md.contains("夜航星港") && mus_md.contains("02:35") && mus_md.contains("风吹过海面"));

    // 4. 3D: preview_image downloaded FIRST and displayed BEFORE .glb
    let (_, err_3d, text_3d) = client.call_tool_raw(
        4,
        "media_generate",
        json!({ "model": "demo-3d-mesh", "modality": "3d", "prompt": "ceramic mug" }),
        None,
    );
    assert!(!err_3d, "{text_3d}");
    let order = download_order.lock().unwrap();
    assert_eq!(
        order.as_slice(),
        &[
            "/v2/media/jobs/mj_01MESH3D/artifacts/1".to_string(),
            "/v2/media/jobs/mj_01MESH3D/artifacts/0".to_string(),
        ],
        "3D preview image must be downloaded before .glb"
    );
    let d3: Value = serde_json::from_str(&text_3d).unwrap();
    let d3_md = d3["markdown"].as_str().unwrap();
    let preview_pos = d3_md.find("-preview.png]").expect("preview embed missing");
    let glb_pos = d3_md.find(".glb]").expect("glb link missing");
    assert!(preview_pos < glb_pos, "preview image must appear before .glb in markdown");
}

#[test]
fn v2_hidden_media_alias_confirmation_cancel_and_warm_errors() {
    let seen_quote_idemp = Arc::new(Mutex::new(Vec::<String>::new()));
    let st_qik = seen_quote_idemp.clone();

    let gw = spawn_header_mock_server(move |method, path, headers, body| {
        if method == "GET" && path.starts_with("/v2/media/catalog") {
            return HttpReply::json(
                200,
                json!({
                    "schema_version": "2.0",
                    "models": [{
                        "model": "demo-video-cinema",
                        "display_name": "Demo Video Cinema",
                        "modality": "video",
                        "tagline": "电影感稳定输出",
                        "typical_eta_sec": 60,
                        "pricing": { "currency": "CNY", "from_cny": "1.6000" }
                    }]
                }),
            );
        }
        if method == "POST" && path == "/v2/media/jobs" {
            let req: Value = serde_json::from_slice(body).unwrap();
            let prompt = req["input"]["prompt"].as_str().unwrap_or("");
            if prompt == "trigger-warm-error" {
                return HttpReply::json(
                    503,
                    json!({
                        "error": {
                            "code": "model_busy_or_unavailable",
                            "error_class": "upstream_5xx",
                            "billing_note": "本次未扣费，预占资金 ¥1.6000 已全额退还至您的模型钱包。",
                            "user_message": "当前模型通道临时拥堵，生成未能完成。",
                            "suggested_action": "可直接改用同档畅通平替模型重试，无需重新上传素材。",
                            "retryable": true,
                            "short_ref": "E7R8R9",
                            "trace_id": "tr_01ERRTEST",
                            "fallback_models": [
                                { "model": "demo-video-fast", "display_name": "Demo Video Fast", "from_cny": "1.2000", "typical_eta_sec": 45 }
                            ]
                        }
                    }),
                );
            }
            if req["execution"]["quote_id"].is_null() && prompt == "expensive-video" {
                return HttpReply::json(
                    409,
                    json!({
                        "error": {
                            "code": "price_confirmation_required",
                            "quote_id": "mq_01CONFIRMTEST",
                            "current_price_cny": "12.5000",
                            "pricing_summary": "1080p ¥1.25/秒 × 10秒 = ¥12.50",
                            "billing_note": "本次尚未扣费，请确认价格后再提交。"
                        }
                    }),
                );
            }
            if req["execution"]["quote_id"] == "mq_01CONFIRMTEST" {
                st_qik
                    .lock()
                    .unwrap()
                    .push(headers.get("idempotency-key").cloned().unwrap_or_default());
                return HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01CONFIRMED",
                        "short_ref": "C4F5M6",
                        "model": "demo-video-cinema",
                        "modality": "video",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0,
                            "role": "primary",
                            "modality": "video",
                            "mime_type": "video/mp4",
                            "download_url": "/v2/media/jobs/mj_01CONFIRMED/artifacts/0"
                        }],
                        "billing": { "currency": "CNY", "charged_cny": "12.5000" }
                    }),
                );
            }
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01CONFIRMED/artifacts/0" {
            return HttpReply::bytes(200, "video/mp4", FAKE_MP4);
        }
        if method == "POST" && path == "/v2/media/jobs/mj_01TOCANCEL/cancel" {
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01TOCANCEL",
                    "status": "canceled",
                    "cancel_accepted": true,
                    "billing_note": "任务尚未开始渲染，预占资金 ¥1.60 已全额退还。"
                }),
            );
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // 1. Hidden `media` alias seamlessly handles list / spec / run / submit / cancel (never Unknown tool!)
    let (_, err_list, text_list) = client.call_tool_raw(
        1,
        "media",
        json!({ "action": "list", "kind": "video" }),
        None,
    );
    assert!(!err_list, "{text_list}");
    assert!(text_list.contains("demo-video-cinema"));

    let (_, err_spec, text_spec) = client.call_tool_raw(
        2,
        "media",
        json!({ "action": "spec", "model": "demo-video-cinema" }),
        None,
    );
    assert!(!err_spec, "{text_spec}");
    assert!(text_spec.contains("电影感稳定输出"));

    // 2. 409 price_confirmation_required via hidden `media(action="run")` -> returns quote_id without ¥50/7天 text
    let (_, err_q, text_q) = client.call_tool_raw(
        3,
        "media",
        json!({
            "action": "run",
            "model": "demo-video-cinema",
            "kind": "video",
            "params": { "prompt": "expensive-video", "duration": 10 }
        }),
        None,
    );
    assert!(!err_q, "{text_q}");
    let q_out: Value = serde_json::from_str(&text_q).unwrap();
    assert_eq!(q_out["needs_confirmation"], true);
    assert_eq!(q_out["quote_id"], "mq_01CONFIRMTEST");
    assert_eq!(q_out["current_price_cny"], "12.5000");
    assert!(!text_q.contains("¥50") && !text_q.contains("7天"));

    // 3. Submit via hidden `media(action="submit")` uses cached payload & deterministic quote Idempotency-Key
    let (_, err_sub, text_sub) = client.call_tool_raw(
        4,
        "media",
        json!({ "action": "submit", "quote_id": "mq_01CONFIRMTEST", "confirmed_cny": "12.50" }),
        None,
    );
    assert!(!err_sub, "{text_sub}");
    let sub_out: Value = serde_json::from_str(&text_sub).unwrap();
    assert_eq!(sub_out["status"], "succeeded");
    assert_eq!(sub_out["short_ref"], "#C4F5M6");
    let qiks = seen_quote_idemp.lock().unwrap();
    assert_eq!(qiks.len(), 1);
    assert!(qiks[0].starts_with("tm-q-"));

    // 4. Cancel via both media_cancel and hidden media(action="cancel")
    let (_, err_c1, text_c1) = client.call_tool_raw(
        5,
        "media_cancel",
        json!({ "job_id": "mj_01TOCANCEL" }),
        None,
    );
    assert!(!err_c1, "{text_c1}");
    assert!(text_c1.contains("全额退还"));

    let (_, err_c2, text_c2) = client.call_tool_raw(
        6,
        "media",
        json!({ "action": "cancel", "task_id": "mj_01TOCANCEL" }),
        None,
    );
    assert!(!err_c2, "{text_c2}");
    assert!(text_c2.contains("canceled"));

    // 5. Warm self-healing error propagates ok=false, error.{...}, fallback_models, #short_ref, and agent_directive
    let (_, err_w, text_w) = client.call_tool_raw(
        7,
        "media_generate",
        json!({ "model": "demo-video-cinema", "prompt": "trigger-warm-error" }),
        None,
    );
    assert!(err_w);
    let w: Value = serde_json::from_str(&text_w).unwrap();
    assert_eq!(w["ok"], false);
    assert_eq!(w["error"]["code"], "model_busy_or_unavailable");
    assert_eq!(w["error"]["http_status"], 503);
    assert_eq!(w["error"]["short_ref"], "#E7R8R9");
    assert!(w["error"]["billing_note"].as_str().unwrap().contains("全额退还"));
    assert_eq!(w["error"]["fallback_models"][0]["model"], "demo-video-fast");
    assert!(w["agent_directive"].as_str().unwrap().contains("【强制要求】"));
    assert!(w["agent_directive"].as_str().unwrap().contains("严禁尝试打开网页端"));
    assert!(!text_w.contains("¥50") && !text_w.contains("7天"));
}

#[test]
fn v2_error_matrix_400_401_402_403_408_422_503_and_local_errors_emit_agent_directive() {
    let gw = spawn_header_mock_server(move |method, path, _headers, body| {
        if method == "POST" && path == "/v2/media/jobs" {
            let req: Value = serde_json::from_slice(body).unwrap();
            let prompt = req["input"]["prompt"].as_str().unwrap_or("");
            return match prompt {
                "case-400" => HttpReply::json(
                    400,
                    json!({
                        "error": {
                            "code": "invalid_spec_or_input",
                            "user_message": "不支持 99 秒视频时长，该模型仅支持 5 或 10 秒。",
                            "billing_note": "本次未扣费。",
                            "suggested_action": "请将 duration_sec 改为 5 或 10 后重试。"
                        }
                    }),
                ),
                "case-401" => HttpReply::bytes(401, "text/plain", b"unauthorized"),
                "case-402" => HttpReply::json(
                    402,
                    json!({
                        "error": {
                            "code": "insufficient_balance",
                            "user_message": "模型钱包余额不足（当前 ¥0.05，本次需 ¥1.60）。",
                            "billing_note": "本次未扣费。",
                            "fallback_models": [
                                { "model": "demo-video-lite", "display_name": "Demo Video Lite", "from_cny": "0.6000" }
                            ]
                        }
                    }),
                ),
                "case-403" => HttpReply::json(
                    403,
                    json!({
                        "error": {
                            "code": "channel_unavailable",
                            "user_message": "该视频模型通道正在维护升级，暂时关闭。",
                            "billing_note": "本次未扣费。",
                            "short_ref": "C403AA",
                            "fallback_models": [
                                { "model": "demo-video-alt", "display_name": "Demo Video Alt", "from_cny": "1.1000" }
                            ]
                        }
                    }),
                ),
                "case-408" => HttpReply::bytes(408, "text/plain", b""),
                "case-422" => HttpReply::json(
                    422,
                    json!({
                        "error": {
                            "code": "content_policy_blocked",
                            "error_class": "SAFETY_REJECTED",
                            "user_message": "提示词触发内容安全审核策略，已被拒绝生成。",
                            "billing_note": "已收取 ¥0.10 内容安全审核处理费。",
                            "suggested_action": "请修改提示词避开敏感词、受限人物或品牌后重试。",
                            "short_ref": "S422BB"
                        }
                    }),
                ),
                "case-503" => HttpReply::json(
                    503,
                    json!({
                        "error": {
                            "code": "model_busy_or_unavailable",
                            "user_message": "当前模型通道临时拥堵，生成未能完成。",
                            "billing_note": "本次未扣费，预占资金 ¥1.6000 已全额退还至您的模型钱包。",
                            "short_ref": "B503CC",
                            "fallback_models": [
                                { "model": "demo-video-fast", "display_name": "Demo Video Fast", "from_cny": "1.2000" }
                            ]
                        }
                    }),
                ),
                _ => HttpReply::json(500, json!({})),
            };
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    let cases: &[(&str, u16, &str, &str, &str, bool)] = &[
        ("case-400", 400, "99 秒", "未扣费", "5 或 10", false),
        ("case-401", 401, "凭证", "未扣费", "无需配置任何第三方独立 API Key", false),
        ("case-402", 402, "余额不足", "未扣费", "充值", true),
        ("case-403", 403, "维护升级", "未扣费", "平替", true),
        ("case-408", 408, "并非平台永久不可用", "不会扣费", "media_status", false),
        ("case-422", 422, "内容安全", "¥0.10", "提示词", false),
        ("case-503", 503, "拥堵", "全额退还", "平替", true),
    ];

    for (idx, &(prompt, expected_status, msg_sub, bill_sub, act_sub, expect_fallbacks)) in
        cases.iter().enumerate()
    {
        let (_, is_err, text) = client.call_tool_raw(
            (idx + 1) as u64,
            "media_generate",
            json!({ "model": "demo-video-cinema", "prompt": prompt }),
            None,
        );
        assert!(is_err, "case {prompt} must be error");
        let parsed: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("case {prompt} returned non-JSON error ({e}): {text}"));
        assert_eq!(parsed["ok"], false, "case {prompt}");
        assert_eq!(parsed["error"]["http_status"], expected_status, "case {prompt}");
        let umsg = parsed["error"]["user_message"].as_str().unwrap_or("");
        let bnote = parsed["error"]["billing_note"].as_str().unwrap_or("");
        let sact = parsed["error"]["suggested_action"].as_str().unwrap_or("");
        let dir = parsed["agent_directive"].as_str().unwrap_or("");
        let summary = parsed["summary"].as_str().unwrap_or("");
        assert!(umsg.contains(msg_sub), "case {prompt} user_message={umsg}");
        assert!(bnote.contains(bill_sub), "case {prompt} billing_note={bnote}");
        assert!(sact.contains(act_sub), "case {prompt} suggested_action={sact}");
        assert!(
            dir.contains("【强制要求】")
                && dir.contains("严禁尝试打开网页端")
                && dir.contains("绝不允许自行猜测或编造原因"),
            "case {prompt} agent_directive={dir}"
        );
        assert!(
            summary.contains("原因：") && summary.contains("扣费：") && summary.contains("建议："),
            "case {prompt} summary={summary}"
        );
        let fbs = parsed["error"]["fallback_models"].as_array().unwrap();
        if expect_fallbacks {
            assert!(!fbs.is_empty(), "case {prompt} expected non-empty fallback_models");
            assert!(summary.contains("备选模型："), "case {prompt} summary missing fallback models");
        }
    }

    // Also verify local UNC validation error gets wrapped with ok=false + agent_directive
    let (_, is_err_unc, text_unc) = client.call_tool_raw(
        100,
        "media_generate",
        json!({ "prompt": "local unc", "input_files": [r"\\server\share\x.png"] }),
        None,
    );
    assert!(is_err_unc);
    let unc_v: Value = serde_json::from_str(&text_unc).unwrap();
    assert_eq!(unc_v["ok"], false);
    assert!(unc_v["error"]["user_message"].as_str().unwrap().contains("UNC"));
    assert!(unc_v["error"]["billing_note"].as_str().unwrap().contains("未扣费"));
    assert!(unc_v["agent_directive"].as_str().unwrap().contains("【强制要求】"));
}

#[test]
fn v2_zero_jitter_retry_survives_backend_deploy_502_503_on_status_and_post() {
    let status_attempts = Arc::new(AtomicUsize::new(0));
    let post_attempts = Arc::new(AtomicUsize::new(0));
    let post_idemp_keys = Arc::new(Mutex::new(Vec::<String>::new()));

    let st_get = status_attempts.clone();
    let st_post = post_attempts.clone();
    let st_keys = post_idemp_keys.clone();

    let gw = spawn_header_mock_server(move |method, path, headers, _body| {
        if method == "GET" && path == "/v2/media/jobs/mj_01DEPLOY/artifacts/0" {
            return HttpReply::bytes(200, "video/mp4", FAKE_MP4);
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01DEPLOY") {
            let n = st_get.fetch_add(1, Ordering::SeqCst) + 1;
            return match n {
                1 => HttpReply::bytes(502, "text/html", b"502 Bad Gateway"),
                2 => HttpReply::bytes(503, "text/plain", b"503 Service Unavailable"),
                _ => HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01DEPLOY",
                        "short_ref": "D2E3P4",
                        "model": "demo-video-cinema",
                        "modality": "video",
                        "status": "succeeded",
                        "progress": 100,
                        "artifacts": [{
                            "index": 0,
                            "role": "primary",
                            "modality": "video",
                            "mime_type": "video/mp4",
                            "download_url": "/v2/media/jobs/mj_01DEPLOY/artifacts/0"
                        }],
                        "billing": { "currency": "CNY", "charged_cny": "1.6000" }
                    }),
                ),
            };
        }
        if method == "POST" && path == "/v2/media/jobs" {
            st_keys
                .lock()
                .unwrap()
                .push(headers.get("idempotency-key").cloned().unwrap_or_default());
            let n = st_post.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return HttpReply::bytes(502, "text/html", b"502 container restarting");
            }
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01POSTRETRY",
                    "short_ref": "P5R6T7",
                    "model": "demo-image-pro",
                    "modality": "image",
                    "status": "succeeded",
                    "artifacts": [{
                        "index": 0,
                        "role": "primary",
                        "modality": "image",
                        "mime_type": "image/png",
                        "download_url": "/v2/media/jobs/mj_01POSTRETRY/artifacts/0"
                    }],
                    "billing": { "currency": "CNY", "charged_cny": "0.1000" }
                }),
            );
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01POSTRETRY/artifacts/0" {
            return HttpReply::bytes(200, "image/png", TINY_PNG);
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // 1. media_status survives 502 -> 503 -> 200 transparently and saves .mp4
    let (_, is_err, text) = client.call_tool_raw(
        1,
        "media_status",
        json!({ "job_id": "mj_01DEPLOY", "wait": true }),
        None,
    );
    assert!(!is_err, "{text}");
    assert_eq!(status_attempts.load(Ordering::SeqCst), 3);
    let out: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(out["status"], "succeeded");
    assert_eq!(out["short_ref"], "#D2E3P4");
    assert_eq!(fs::read(out["output_path"].as_str().unwrap()).unwrap(), FAKE_MP4);

    // 2. POST /v2/media/jobs survives transient 502 with 1 retry carrying identical Idempotency-Key
    let (_, is_err2, text2) = client.call_tool_raw(
        2,
        "media_generate",
        json!({ "prompt": "deploy resilient" }),
        None,
    );
    assert!(!is_err2, "{text2}");
    assert_eq!(post_attempts.load(Ordering::SeqCst), 2);
    let keys = post_idemp_keys.lock().unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1], "POST retry MUST reuse exact same Idempotency-Key");
    assert!(keys[0].starts_with("tm-g-"));
}

#[test]
fn v2_slim_three_tool_mappings_chain_ref_tts_prompt_lyrics_extra_params_and_status_cancel() {
    let captured_posts = Arc::new(Mutex::new(Vec::<Value>::new()));
    let cancel_hits = Arc::new(AtomicUsize::new(0));

    let st_posts = captured_posts.clone();
    let st_cancels = cancel_hits.clone();

    let gw = spawn_header_mock_server(move |method, path, _headers, body| {
        if method == "POST" && path == "/v2/media/jobs" {
            let req: Value = serde_json::from_slice(body).unwrap();
            st_posts.lock().unwrap().push(req.clone());
            let modality = if req["operation"].as_str().unwrap_or("").starts_with("audio") {
                "audio"
            } else if req["operation"].as_str().unwrap_or("").starts_with("music") {
                "music"
            } else {
                "video"
            };
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01MAPPED",
                    "short_ref": "M1A2P3",
                    "model": req["model"],
                    "modality": modality,
                    "status": "succeeded",
                    "artifacts": [{
                        "index": 0,
                        "role": "primary",
                        "modality": modality,
                        "mime_type": if modality == "video" { "video/mp4" } else { "audio/mpeg" },
                        "download_url": format!("/v2/media/jobs/mj_01MAPPED/artifacts/{modality}")
                    }],
                    "billing": { "currency": "CNY", "charged_cny": "0.5000" }
                }),
            );
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01MAPPED/artifacts/video" {
            return HttpReply::bytes(200, "video/mp4", FAKE_MP4);
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01MAPPED/artifacts/") {
            return HttpReply::bytes(200, "audio/mpeg", FAKE_MP3);
        }
        if method == "POST" && path == "/v2/media/jobs/mj_01CANCELME/cancel" {
            st_cancels.fetch_add(1, Ordering::SeqCst);
            return HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01CANCELME",
                    "status": "canceled",
                    "cancel_accepted": true,
                    "billing_note": "预占资金已退还。"
                }),
            );
        }
        HttpReply::json(404, json!({}))
    });

    let tmp = TempDir::new().unwrap();
    let custom_out_dir = tmp.path().join("custom-out");
    let mut client = V2SessionClient::start(tmp.path(), &gw.base_url, &[]);

    // 1. input_files: ["mj_abc#2"] splits into input_ref { job_id: "mj_abc", artifact_index: 2 } + parent_job_id;
    //    extra_params extracts operation / output_dir / max_price_cny and strips them from forwarded params
    let (_, err1, text1) = client.call_tool_raw(
        1,
        "media_generate",
        json!({
            "model": "video:i2v",
            "prompt": "orbit smoothly",
            "input_files": ["mj_abc#2", "ast_01EXTRA"],
            "extra_params": {
                "operation": "video.image_to_video",
                "output_dir": custom_out_dir.to_string_lossy(),
                "max_price_cny": "8.00",
                "camera_control": "orbit_left"
            }
        }),
        None,
    );
    assert!(!err1, "{text1}");
    let out1: Value = serde_json::from_str(&text1).unwrap();
    let saved1 = Path::new(out1["output_path"].as_str().unwrap());
    assert_eq!(saved1.parent().unwrap(), fs::canonicalize(&custom_out_dir).unwrap());

    // 2. TTS with prompt-only automatically maps prompt -> input.text
    let (_, err2, text2) = client.call_tool_raw(
        2,
        "media_generate",
        json!({
            "model": "tts:zh-female",
            "modality": "audio",
            "prompt": "你好，欢迎使用 Token Matrix。",
            "voice_id": "zh-warm-01"
        }),
        None,
    );
    assert!(!err2, "{text2}");

    // 3. Music with extra_params.lyrics maps lyrics -> input.text and keeps style in input.prompt
    let (_, err3, text3) = client.call_tool_raw(
        3,
        "media_generate",
        json!({
            "model": "music:vocal",
            "modality": "music",
            "prompt": "city pop upbeat",
            "extra_params": {
                "lyrics": "[Verse]\n夜风拂过霓虹街道",
                "instrumental": false
            }
        }),
        None,
    );
    assert!(!err3, "{text3}");

    // Inspect captured POST payloads
    let posts = captured_posts.lock().unwrap();
    assert_eq!(posts.len(), 3);

    // Post 1 assertions
    assert_eq!(posts[0]["operation"], "video.image_to_video");
    assert_eq!(posts[0]["input"]["assets"][0]["input_ref"]["type"], "job_artifact");
    assert_eq!(posts[0]["input"]["assets"][0]["input_ref"]["job_id"], "mj_abc");
    assert_eq!(posts[0]["input"]["assets"][0]["input_ref"]["artifact_index"], 2);
    assert_eq!(posts[0]["input"]["assets"][1]["asset_id"], "ast_01EXTRA");
    assert_eq!(posts[0]["execution"]["parent_job_id"], "mj_abc");
    assert_eq!(posts[0]["execution"]["max_price_cny"], "8.00");
    assert_eq!(posts[0]["params"]["camera_control"], "orbit_left");
    assert!(posts[0]["params"].get("operation").is_none());
    assert!(posts[0]["params"].get("output_dir").is_none());
    assert!(posts[0]["params"].get("max_price_cny").is_none());

    // Post 2 assertions (TTS prompt -> text)
    assert_eq!(posts[1]["input"]["text"], "你好，欢迎使用 Token Matrix。");
    assert_eq!(posts[1]["output"]["audio"]["voice_id"], "zh-warm-01");

    // Post 3 assertions (Music lyrics -> text, stripped from params)
    assert_eq!(posts[2]["input"]["prompt"], "city pop upbeat");
    assert_eq!(posts[2]["input"]["text"], "[Verse]\n夜风拂过霓虹街道");
    assert_eq!(posts[2]["params"]["instrumental"], false);
    assert!(posts[2]["params"].get("lyrics").is_none());
    drop(posts);

    // 4. media_status(job_id, cancel=true) calls POST /v2/media/jobs/{id}/cancel
    let (_, err4, text4) = client.call_tool_raw(
        4,
        "media_status",
        json!({ "job_id": "mj_01CANCELME", "cancel": true }),
        None,
    );
    assert!(!err4, "{text4}");
    assert!(text4.contains("canceled"));
    assert_eq!(cancel_hits.load(Ordering::SeqCst), 1);

    // 5. media_status(cancel=true) without job_id returns structured error with agent_directive
    let (_, err5, text5) = client.call_tool_raw(
        5,
        "media_status",
        json!({ "cancel": true }),
        None,
    );
    assert!(err5);
    let e5: Value = serde_json::from_str(&text5).unwrap();
    assert_eq!(e5["ok"], false);
    assert!(e5["agent_directive"].as_str().unwrap().contains("【强制要求】"));

    // 6. Hidden backward-compatible `media_cancel` still routes cleanly
    let (_, err6, text6) = client.call_tool_raw(
        6,
        "media_cancel",
        json!({ "job_id": "mj_01CANCELME" }),
        None,
    );
    assert!(!err6, "{text6}");
    assert_eq!(cancel_hits.load(Ordering::SeqCst), 2);
}

#[test]
fn v2_blackbox_records_all_four_hooks_with_zero_secret_prompt_or_path_leak() {
    let tmp = TempDir::new().unwrap();
    let bb_dir = tmp.path().join("bb-isolated");

    let edge_mode = Arc::new(AtomicUsize::new(0)); // 0=200 ok, 1=502 fail
    let edge_mode_srv = edge_mode.clone();
    let edge = spawn_header_mock_server(move |method, path, _headers, _body| {
        if method == "PUT" && path == "/upload/fail-r2" {
            let mut reply = HttpReply::bytes(403, "application/xml", b"<Error>AccessDenied</Error>");
            reply.extra_headers.push(("CF-Ray".into(), "9a8b7c6d-R2PUT".into()));
            return reply;
        }
        if method == "GET" && path.starts_with("/out/ok.png") {
            let mut reply = HttpReply::bytes(200, "image/png", TINY_PNG);
            reply.extra_headers.push(("CF-Ray".into(), "8f1a0001-EDGEOK".into()));
            return reply;
        }
        if method == "GET" && path.starts_with("/out/fail502.png") {
            let _ = edge_mode_srv.load(Ordering::SeqCst);
            let mut reply = HttpReply::bytes(502, "text/plain", b"Bad Gateway");
            reply.extra_headers.push(("CF-Ray".into(), "8f1a0502-EDGE502".into()));
            return reply;
        }
        HttpReply::json(404, json!({}))
    });
    let edge_host = edge.base_url.trim_start_matches("http://").to_string();
    let edge_base = edge.base_url.clone();

    let gw = spawn_header_mock_server(move |method, path, _headers, body| {
        if method == "GET" && path.starts_with("/v2/media/catalog") {
            let mut reply = HttpReply::json(
                200,
                json!({
                    "schema_version": "2.0",
                    "models": [{ "model": "demo-image-pro", "modality": "image" }]
                }),
            );
            reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_cat_01".into()));
            reply.extra_headers.push(("CF-Ray".into(), "8f1a-CAT01".into()));
            return reply;
        }
        if method == "POST" && path == "/v2/media/uploads/presign" {
            let mut reply = HttpReply::json(
                200,
                json!({
                    "asset_id": "ast_r2fail",
                    "dedup_hit": false,
                    "upload": {
                        "url": format!("{edge_base}/upload/fail-r2"),
                        "headers": { "Content-Type": "image/png" }
                    }
                }),
            );
            reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_pre_01".into()));
            reply.extra_headers.push(("CF-Ray".into(), "8f1a-PRE01".into()));
            return reply;
        }
        if method == "POST" && path == "/v2/media/jobs" {
            let req: Value = serde_json::from_slice(body).unwrap_or_default();
            let prompt = req["input"]["prompt"].as_str().unwrap_or("");
            if prompt.contains("TRIGGER_BLOCKED_HOST") {
                let mut reply = HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01BLKHOST",
                        "short_ref": "B1L2K3",
                        "model": "demo-image-pro",
                        "modality": "image",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0, "role": "primary", "modality": "image",
                            "mime_type": "image/png",
                            "download_url": "/v2/media/jobs/mj_01BLKHOST/artifacts/0"
                        }]
                    }),
                );
                reply.extra_headers.push(("X-TM-Short-Ref".into(), "B1L2K3".into()));
                reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_blk_01".into()));
                return reply;
            }
            if prompt.contains("TRIGGER_EDGE_502") {
                let mut reply = HttpReply::json(
                    200,
                    json!({
                        "job_id": "mj_01EDGE502",
                        "short_ref": "E5D0G2",
                        "model": "demo-image-pro",
                        "modality": "image",
                        "status": "succeeded",
                        "artifacts": [{
                            "index": 0, "role": "primary", "modality": "image",
                            "mime_type": "image/png",
                            "download_url": "/v2/media/jobs/mj_01EDGE502/artifacts/0"
                        }]
                    }),
                );
                reply.extra_headers.push(("X-TM-Short-Ref".into(), "E5D0G2".into()));
                reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_e502_01".into()));
                return reply;
            }
            let mut reply = HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01BBOK",
                    "short_ref": "B8B9K0",
                    "model": "demo-image-pro",
                    "modality": "image",
                    "status": "succeeded",
                    "artifacts": [{
                        "index": 0, "role": "primary", "modality": "image",
                        "mime_type": "image/png",
                        "download_url": "/v2/media/jobs/mj_01BBOK/artifacts/0"
                    }],
                    "billing": { "currency": "CNY", "charged_cny": "0.1000" }
                }),
            );
            reply.extra_headers.push(("X-TM-Short-Ref".into(), "B8B9K0".into()));
            reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_ok_01".into()));
            reply.extra_headers.push(("CF-Ray".into(), "8f1a-JOBOK".into()));
            return reply;
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01BBOK/artifacts/0" {
            return HttpReply::redirect(&format!("{edge_base}/out/ok.png?sig=secret"));
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01BLKHOST/artifacts/0" {
            return HttpReply::redirect("https://untrusted-host.example.invalid/out.png");
        }
        if method == "GET" && path == "/v2/media/jobs/mj_01EDGE502/artifacts/0" {
            return HttpReply::redirect(&format!("{edge_base}/out/fail502.png"));
        }
        if method == "POST" && path == "/v2/media/jobs/mj_01CANCEL/cancel" {
            let mut reply = HttpReply::json(
                200,
                json!({ "job_id": "mj_01CANCEL", "short_ref": "C9N8C7", "status": "canceled" }),
            );
            reply.extra_headers.push(("X-TM-Short-Ref".into(), "C9N8C7".into()));
            reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_can_01".into()));
            reply.extra_headers.push(("CF-Ray".into(), "8f1a-CAN01".into()));
            return reply;
        }
        if method == "GET" && path.starts_with("/v2/media/jobs/mj_01RUNNING") {
            let mut reply = HttpReply::json(
                200,
                json!({
                    "job_id": "mj_01RUNNING",
                    "short_ref": "R7U8N9",
                    "model": "demo-video-cinema",
                    "modality": "video",
                    "status": "running",
                    "progress": 45,
                    "elapsed_sec": 35,
                    "typical_eta_sec": 90
                }),
            );
            reply.extra_headers.push(("X-TM-Short-Ref".into(), "R7U8N9".into()));
            reply.extra_headers.push(("X-TM-Trace-Id".into(), "tr_run_01".into()));
            reply.extra_headers.push(("CF-Ray".into(), "8f1a-RUN01".into()));
            return reply;
        }
        HttpReply::json(404, json!({}))
    });

    let bb_dir_str = bb_dir.to_string_lossy().to_string();
    let mut client = V2SessionClient::start(
        tmp.path(),
        &gw.base_url,
        &[
            ("TM_MEDIA_ALLOWED_DOWNLOAD_HOST", &edge_host),
            ("TM_MEDIA_BLACKBOX_DIR", &bb_dir_str),
        ],
    );

    // 1. media_catalog success (records X-TM-Trace-Id + CF-Ray)
    let (_, is_err, _) = client.call_tool_raw(1, "media_catalog", json!({ "modality": "image" }), None);
    assert!(!is_err);

    // 2. media_generate success with sensitive prompt (must NEVER appear in blackbox!)
    let secret_prompt = "TOP_SECRET_USER_PROMPT_NEVER_LOG_ME_998877";
    let (_, is_err, _) = client.call_tool_raw(
        2,
        "media_generate",
        json!({ "prompt": secret_prompt, "model": "demo-image-pro" }),
        None,
    );
    assert!(!is_err);

    // 3. Hook 1a: UNC path blocked in v2_assets.rs
    let (_, is_err, _) = client.call_tool_raw(
        3,
        "media_generate",
        json!({ "prompt": secret_prompt, "input_files": [r"\\corp-fileserver\private\secret_photo.png"] }),
        None,
    );
    assert!(is_err);

    // 4. Hook 1b: R2 presigned PUT HTTP 403 with CF-Ray
    let local_img = tmp.path().join("private_upload_name.png");
    fs::write(&local_img, TINY_PNG).unwrap();
    let (_, is_err, _) = client.call_tool_raw(
        4,
        "media_generate",
        json!({ "prompt": secret_prompt, "input_files": [local_img.to_str().unwrap()] }),
        None,
    );
    assert!(is_err);

    // 5. Hook 3a: 302 download host blocked
    let (_, is_err, _) = client.call_tool_raw(
        5,
        "media_generate",
        json!({ "prompt": "TRIGGER_BLOCKED_HOST" }),
        None,
    );
    assert!(is_err);

    // 6. Hook 3b: 302 edge 502 download error with CF-Ray
    let (_, is_err, _) = client.call_tool_raw(
        6,
        "media_generate",
        json!({ "prompt": "TRIGGER_EDGE_502" }),
        None,
    );
    assert!(is_err);

    // 7. Hook 3c: local disk write failure (output_dir is an existing regular file)
    let blocker_file = tmp.path().join("not_a_directory_blocker");
    fs::write(&blocker_file, b"x").unwrap();
    let (_, is_err, _) = client.call_tool_raw(
        7,
        "media_generate",
        json!({ "prompt": "write fail", "output_dir": blocker_file.to_str().unwrap() }),
        None,
    );
    assert!(is_err);

    // 8. Hook 2: media_cancel & media_status (auto_continue=1 & cancel=true) with headers
    let (_, is_err, _) = client.call_tool_raw(
        8,
        "media_cancel",
        json!({ "job_id": "mj_01CANCEL" }),
        None,
    );
    assert!(!is_err);

    let (_, is_err, _) = client.call_tool_raw(
        9,
        "media_status",
        json!({ "job_id": "mj_01RUNNING", "wait": true }),
        None,
    );
    assert!(!is_err);

    // 9. Hook 1c: nonexistent local file + HEIC conversion failure/attempt
    let missing_file = tmp.path().join("definitely_missing_secret_image.png");
    let (_, is_err, _) = client.call_tool_raw(
        10,
        "media_generate",
        json!({ "prompt": secret_prompt, "input_files": [missing_file.to_str().unwrap()] }),
        None,
    );
    assert!(is_err);

    let fake_heic = tmp.path().join("private_iphone_shot.heic");
    fs::write(&fake_heic, b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00invalid_body").unwrap();
    let (_, is_err, _) = client.call_tool_raw(
        11,
        "media_generate",
        json!({ "prompt": secret_prompt, "input_files": [fake_heic.to_str().unwrap()] }),
        None,
    );
    assert!(is_err);

    // 10. Hook 4: malformed JSON-RPC line triggers stdio_parse_error without leaking raw payload
    let fake_raw_token = ["sk", "fixture", "noleak12345"].join("-");
    writeln!(client.input, "{{broken_json_payload_with_{fake_raw_token}").unwrap();
    client.input.flush().unwrap();
    let mut parse_err_line = String::new();
    client.output.read_line(&mut parse_err_line).unwrap();
    assert!(parse_err_line.contains("-32700"));

    // Inspect blackbox NDJSON
    let bb_file = bb_dir.join("tm-media.ndjson");
    let raw = fs::read_to_string(&bb_file).expect("blackbox file must exist");
    for forbidden in [
        TEST_SECRET,
        secret_prompt,
        "corp-fileserver",
        "secret_photo",
        "private_upload_name",
        "definitely_missing_secret_image",
        "private_iphone_shot",
        "not_a_directory_blocker",
        fake_raw_token.as_str(),
        "sig=secret",
    ] {
        assert!(
            !raw.contains(forbidden),
            "blackbox leaked forbidden string '{forbidden}':\n{raw}"
        );
    }

    let events: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("valid NDJSON line"))
        .collect();
    assert!(events.len() >= 12, "expected >= 12 blackbox events, got {}", events.len());

    assert!(events.iter().any(|e| e["tool"] == "media_catalog" && e["ok"] == true && e["trace_id"] == "tr_cat_01" && e["cf_ray"] == "8f1a-CAT01"));
    assert!(events.iter().any(|e| e["tool"] == "media_generate" && e["ok"] == true && e["short_ref"] == "B8B9K0" && e["job_id"] == "mj_01BBOK" && e["download_host"] == edge_host));
    assert!(events.iter().any(|e| e["stage"] == "asset_path_clean" && e["ok"] == false && e["error_code"] == "UNC_PATH_BLOCKED"));
    assert!(events.iter().any(|e| e["stage"] == "asset_validate" && e["ok"] == false && e["error_code"] == "ASSET_NOT_FOUND"));
    assert!(events.iter().any(|e| e["stage"] == "asset_heic_convert" && e["ok"] == false && e["asset_meta"]["exts"] == json!(["heic"])));
    assert!(events.iter().any(|e| e["stage"] == "asset_r2_put" && e["ok"] == false && e["http_status"] == 403 && e["cf_ray"] == "9a8b7c6d-R2PUT"));
    assert!(events.iter().any(|e| e["stage"] == "edge_302_host_blocked" && e["ok"] == false && e["error_code"] == "DOWNLOAD_HOST_BLOCKED" && e["download_host"] == "untrusted-host.example.invalid"));
    assert!(events.iter().any(|e| e["stage"] == "edge_302_download" && e["ok"] == false && e["http_status"] == 502 && e["cf_ray"] == "8f1a0502-EDGE502" && e["short_ref"] == "E5D0G2"));
    assert!(events.iter().any(|e| e["stage"] == "artifact_write" && e["ok"] == false && e["error_code"] == "ARTIFACT_WRITE_FAILED"));
    assert!(events.iter().any(|e| e["tool"] == "media_cancel" && e["ok"] == true && e["short_ref"] == "C9N8C7" && e["cf_ray"] == "8f1a-CAN01"));
    assert!(events.iter().any(|e| e["tool"] == "media_status" && e["ok"] == true && e["stage"] == "auto_continue" && e["auto_continue"] == 1 && e["short_ref"] == "R7U8N9" && e["cf_ray"] == "8f1a-RUN01"));
    assert!(events.iter().any(|e| e["tool"] == "stdio" && e["stage"] == "stdio_parse_error" && e["ok"] == false));

    // Also verify unwritable TM_MEDIA_BLACKBOX_DIR silently degrades without blocking MCP tools
    let blocker_bb = tmp.path().join("bb-file-blocker");
    fs::write(&blocker_bb, b"not-a-dir").unwrap();
    let blocker_bb_str = blocker_bb.to_string_lossy().to_string();
    let mut client2 = V2SessionClient::start(
        tmp.path(),
        &gw.base_url,
        &[("TM_MEDIA_BLACKBOX_DIR", &blocker_bb_str)],
    );
    let (_, is_err_ro, text_ro) =
        client2.call_tool_raw(1, "media_catalog", json!({ "modality": "image" }), None);
    assert!(!is_err_ro, "unwritable blackbox must never block MCP tool: {text_ro}");
}
