use super::*;

struct Session {
    child: std::process::Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Session {
    fn start(home: &Path, server: &MockServer) -> Self {
        write_grok_config(home, &server.base_url);
        let mut child = Command::new(bin_path())
            .args(["serve", "--host", "grok"])
            .current_dir(home)
            .env("TM_MEDIA_HOME", home)
            .env("HOME", home)
            .env("TM_MEDIA_POLL_INTERVAL_MS", "20")
            .env("TM_MEDIA_MAX_WAIT_SECS", "5")
            .env("TM_MEDIA_FORCE_V1", "1")
            .env_remove("TM_MEDIA_LEGACY_TOOLS")
            .env_remove("TM_MEDIA_GATEWAY_URL")
            .env_remove("TM_MEDIA_API_KEY")
            .env_remove("TM_MEDIA_SITE_URL")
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

    fn rpc(&mut self, method: &str) -> Value {
        send_rpc(
            &mut self.input,
            &mut self.output,
            &json!({"jsonrpc":"2.0","id":1,"method":method}),
        )["result"]
            .clone()
    }

    #[track_caller]
    fn call(&mut self, args: Value) -> Value {
        let (err, text) = call_tool(&mut self.input, &mut self.output, 2, "media", args);
        assert!(!text.contains(TEST_SECRET) && !text.contains("never-expose"));
        assert!(!err, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    fn reject(&mut self, tool: &str, args: Value) {
        let (err, text) = call_tool(&mut self.input, &mut self.output, 3, tool, args);
        assert!(!text.contains(TEST_SECRET) && !text.contains("never-expose"));
        assert!(err, "{text}");
    }
}

fn ok(value: Value) -> (u16, String, Vec<u8>) {
    (
        200,
        "application/json".into(),
        value.to_string().into_bytes(),
    )
}

fn item(kind: &str, path: &str) -> Value {
    let cap = match kind {
        "audio" => "speech",
        "3d" => "model3d",
        other => other,
    };
    let unit = match kind {
        "image" => "per_image",
        "video" => "per_second",
        "3d" => "per_item",
        _ => "per_request",
    };
    let mut entry = json!({"kind":kind,"id":format!("xj-demo-{kind}"),"unit":unit,"price_cny":0.25,
        "family":"xj", "operations":["generate"], "x_capability":cap, "sellable":true,
        "default_wallet_only":true,"x_spec":{"capability":cap},"estimated":false,
        "endpoints":{"quote":"/api/v1/media/quote","generate":format!("/api/v1/media/{path}")}});
    if kind == "enhance" {
        entry["x_spec"]["enhance"] = json!({"media_kind":"image"});
    }
    entry
}

#[test]
fn compact_discovery_quote_replay_and_proxy_files() {
    for (kind, path, params, mime, bytes) in [
        (
            "image",
            "images",
            json!({"prompt":"test","n":2}),
            "image/png",
            TINY_PNG,
        ),
        (
            "video",
            "videos",
            json!({"prompt":"test","seconds":5}),
            "video/mp4",
            FAKE_MP4,
        ),
        (
            "audio",
            "audio/speech",
            json!({"input":"配音"}),
            "audio/mpeg",
            FAKE_MP3,
        ),
        (
            "3d",
            "3d/generations",
            json!({"prompt":"cup"}),
            "model/gltf-binary",
            FAKE_GLB,
        ),
        (
            "enhance",
            "enhance",
            json!({"image":"file:input.png"}),
            "image/webp",
            TINY_WEBP,
        ),
    ] {
        let model = format!("xj-demo-{kind}");
        let id = format!("mt_{}", "1".repeat(64));
        let quote = format!("mq_{}", "2".repeat(32));
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let posted = Arc::new(Mutex::new(Vec::new()));
        let captured = posted.clone();
        let server = spawn_mock_server(move |method, url, headers, body| {
            seen.fetch_add(1, Ordering::SeqCst);
            if url == "/api/media-pricing" {
                assert!(!headers.contains_key("authorization"));
                return ok(json!({"apiBaseUrl":"https://example.invalid",
                    "items":[{"kind":"image","model":"classic"}],
                    "mcp":{"instructions":"never-expose"}}));
            }
            if url == "/api/v1/media/models" {
                assert_eq!(
                    headers.get("authorization"),
                    Some(&format!("Bearer {TEST_SECRET}"))
                );
                let mut malformed = item("image", "images");
                malformed["id"] = json!("xj-bad");
                malformed["endpoints"]["generate"] = json!("https://example.invalid/");
                return ok(json!({"data":[item(kind,path),malformed]}));
            }
            assert_eq!(
                headers.get("authorization"),
                Some(&format!("Bearer {TEST_SECRET}"))
            );
            let qid = format!("mq_{}", "2".repeat(32));
            let tid = format!("mt_{}", "1".repeat(64));
            let base = format!("/api/v1/media/{path}");
            if method == "POST" {
                captured.lock().unwrap().push(body.to_vec());
                if url == "/api/v1/media/quote" {
                    return ok(json!({"quote_id":qid,"model":format!("xj-demo-{kind}"),
                        "amount_cny":"0.2500","expires_at":"2099-01-01T00:00:00Z"}));
                }
                assert_eq!(url, base);
                assert_eq!(headers.get("x-media-quote-id"), Some(&qid));
                assert_eq!(headers.get("x-client-request-id"), Some(&qid));
                return ok(
                    json!({"kind":kind,"id":tid,"status":"unknown","reservation_status":"held","reserved_cny":"0.2500"}),
                );
            }
            if url == format!("/api/v1/media/quotes/{qid}") {
                return ok(json!({"kind":kind,"id":tid,"status":"in_progress"}));
            }
            if url == format!("{base}/{tid}") {
                return ok(
                    json!({"kind":kind,"id":tid,"status":"completed","output_count":if kind=="image"{2}else{1},
                    "url":"https://example.invalid/never-expose","reservation_status":"settled","amount_cny":"0.2500"}),
                );
            }
            assert!(url.starts_with(&format!("{base}/{tid}/content?index=")));
            (200, mime.into(), bytes.to_vec())
        });
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("input.png"), TINY_PNG).unwrap();
        let mut client = Session::start(tmp.path(), &server);
        assert!(
            !client
                .rpc("initialize")
                .to_string()
                .contains("never-expose")
        );
        let tools = client.rpc("tools/list");
        assert_eq!(tools["tools"].as_array().unwrap().len(), 1);
        assert_eq!(tools["tools"][0]["name"], "media");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let listing = client.call(json!({"action":"list"}));
        assert_eq!(listing["count"], 2);
        assert!(!listing.to_string().contains("x_spec"));
        assert_eq!(
            client.call(json!({"action":"spec","model":model}))["x_spec"]["capability"],
            item(kind, path)["x_capability"]
        );
        let offered = client.call(json!({"action":"quote","model":model,"params":params}));
        assert_eq!(offered["quote_id"], quote);
        client.reject("media", json!({"action":"submit","quote_id":quote}));
        client.reject(
            "media",
            json!({"action":"submit","quote_id":quote,"confirmed_cny":"0.2499"}),
        );
        client.reject(
            "media",
            json!({"action":"submit","quote_id":quote,"confirmed_cny":"1","params":{"n":4}}),
        );
        client.reject("generate_image", json!({"model":model,"prompt":"example"}));
        client.reject(
            "invoke_media_model",
            json!({"model":"classic","payload":{"model":model}}),
        );
        assert_eq!(posted.lock().unwrap().len(), 1);
        fs::write(tmp.path().join("input.png"), b"not media").unwrap();
        for _ in 0..2 {
            let order =
                client.call(json!({"action":"submit","quote_id":quote,"confirmed_cny":"0.25"}));
            assert_eq!(order["task_id"], id);
            assert_eq!(order["status"], "unknown");
            assert_eq!(order["reservation_status"], "held");
        }
        let requests = posted.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0], requests[1]);
        assert_eq!(requests[1], requests[2]);
        if kind == "enhance" {
            let sent: Value = serde_json::from_slice(&requests[0]).unwrap();
            assert!(
                sent["image"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/png;base64,")
            );
        }
        drop(requests);
        drop(client);
        let mut client = Session::start(tmp.path(), &server);
        assert_eq!(
            client.call(json!({"action":"task","quote_id":quote}))["task_id"],
            id
        );
        let task = client.call(json!({"action":"task","kind":kind,"task_id":id}));
        assert_eq!(task["reservation_status"], "settled");
        let files = task["files"].as_array().unwrap();
        assert_eq!(files.len(), if kind == "image" { 2 } else { 1 });
        for file in files {
            assert_eq!(file["mime_type"], mime);
            let path = Path::new(file["absolute_path"].as_str().unwrap());
            assert_eq!(
                path.parent().unwrap(),
                fs::canonicalize(tmp.path()).unwrap()
            );
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert!(file["markdown"].as_str().unwrap().contains("file:"));
        }
    }
}

#[test]
fn compact_classic_only_catalog_still_generates_and_downloads() {
    let posted = Arc::new(AtomicUsize::new(0));
    let count = posted.clone();
    let server = spawn_mock_server(move |method, path, _, _| {
        if method == "POST" {
            count.fetch_add(1, Ordering::SeqCst);
        }
        match path {
            // 原版站点不解析查询串，响应也没有报价字段。
            request if request.split('?').next() == Some("/api/media-pricing") => {
                ok(json!({"items":[
                    {"kind":"image","model":"example-img","priceCny":0.1},
                    {"kind":"video","model":"example-vid","tiersCny":{"720p":0.2},"unit":"per_second","walletOnly":true}
                ]}))
            }
            "/v1/images/generations" => {
                ok(json!({"data":[{"b64_json":BASE64_STANDARD.encode(TINY_PNG)}]}))
            }
            "/v1/videos/generations" => ok(json!({"task_id":"vid-42"})),
            "/v1/videos/vid-42" => ok(json!({"status":"done"})),
            "/v1/videos/vid-42/content" => (200, "video/mp4".into(), FAKE_MP4.to_vec()),
            _ => (404, "text/plain".into(), vec![]),
        }
    });
    let tmp = TempDir::new().unwrap();
    let mut client = Session::start(tmp.path(), &server);
    assert_eq!(client.call(json!({"action":"list"}))["count"], 2);
    client.reject(
        "generate_video",
        json!({"model":"example-vid","prompt":"test"}),
    );
    for (model, params, cost) in [
        ("example-img", json!({"prompt":"cat"}), "0.1000"),
        (
            "example-vid",
            json!({"prompt":"waves","duration":5}),
            "1.0000",
        ),
    ] {
        let q = client.call(json!({"action":"quote","model":model,"params":params}));
        assert_eq!(q["amount_cny"], cost);
        assert!(q["warning"].is_string());
        let args = json!({"action":"submit","quote_id":q["quote_id"],"confirmed_cny":cost});
        let result = client.call(args.clone());
        client.reject("media", args);
        if model == "example-img" {
            assert!(
                tmp.path()
                    .read_dir()
                    .unwrap()
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|v| v == "png"))
            );
        } else {
            // 默认 wait: true，submit 一步同步等待并直接下载成品。
            assert_eq!(result["status"], "done");
            assert!(
                tmp.path()
                    .read_dir()
                    .unwrap()
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|v| v == "mp4"))
            );
        }
    }
    // 显式传 wait: false 仍支持异步查单 classic:<id>。
    let async_q = client.call(json!({
        "action":"quote",
        "model":"example-vid",
        "params":{"prompt":"clouds","duration":5,"wait":false}
    }));
    let async_res = client.call(json!({
        "action":"submit",
        "quote_id":async_q["quote_id"],
        "confirmed_cny":"1.0000"
    }));
    assert_eq!(async_res["task_id"], "classic:vid-42");
    let fetched = client.call(json!({
        "action":"task",
        "kind":"video",
        "model":"example-vid",
        "task_id":async_res["task_id"]
    }));
    assert_eq!(fetched["status"], "done");
    assert_eq!(posted.load(Ordering::SeqCst), 3);
}

#[test]
fn compact_blocks_delisted_changed_expired_or_foreign_quotes() {
    let mode = Arc::new(AtomicUsize::new(0));
    let current = mode.clone();
    let submitted = Arc::new(AtomicUsize::new(0));
    let seen = submitted.clone();
    let server = spawn_mock_server(move |_, path, _, _| {
        let phase = current.load(Ordering::SeqCst);
        match path {
            "/api/media-pricing" => ok(json!({"items":[]})),
            "/api/v1/media/models" => {
                let mut m = item("image", "images");
                if phase == 1 {
                    m["sellable"] = json!(false);
                }
                if phase == 2 {
                    m["endpoints"]["quote"] = json!(null);
                }
                if phase == 3 {
                    return (403, "text/plain".into(), b"never-expose".to_vec());
                }
                ok(json!({"data":[m]}))
            }
            "/api/v1/media/quote" => ok(json!({"model":"xj-demo-image","amount_cny":"0.0100",
                "quote_id":format!("mq_{}","3".repeat(32)),"expires_at":if phase==4{"2000-01-01T00:00:00Z"}else{"2099-01-01T00:00:00Z"}})),
            _ => {
                seen.fetch_add(1, Ordering::SeqCst);
                (500, "text/plain".into(), TEST_SECRET.as_bytes().to_vec())
            }
        }
    });
    let tmp = TempDir::new().unwrap();
    let mut client = Session::start(tmp.path(), &server);
    let quote = json!({"action":"quote","model":"xj-demo-image","params":{"prompt":"flower"}});
    let id = client.call(quote.clone())["quote_id"].clone();
    let pay = json!({"action":"submit","confirmed_cny":"0.01","quote_id":id});
    for phase in 1..=3 {
        mode.store(phase, Ordering::SeqCst);
        assert_eq!(client.call(json!({"action":"list"}))["count"], 0);
        client.reject("media", quote.clone());
        client.reject("media", pay.clone());
    }
    mode.store(4, Ordering::SeqCst);
    client.reject("media", quote);
    mode.store(0, Ordering::SeqCst);
    let file = tmp.path().join(".grok/config.toml");
    let cfg = fs::read_to_string(&file).unwrap();
    fs::write(&file, cfg.replace(TEST_SECRET, "fixture-other-user")).unwrap();
    client.reject("media", pay.clone());
    fs::write(&file, cfg).unwrap();
    client.reject("media", pay);
    assert_eq!(submitted.load(Ordering::SeqCst), 0);
}

#[test]
fn compact_refuses_unsafe_files_and_invalid_task_responses() {
    let server = spawn_mock_server(|_, path, _, _| {
        if path == "/api/v1/media/models" {
            let mut m = item("3d", "3d/generations");
            m["x_spec"] = json!({"capability":"model3d","max_reference_images":6,"model3d":{"requires_multi_view":true}});
            return ok(json!({"data":[m,item("image","images")]}));
        }
        if path.contains("/content") {
            return (200, "image/png".into(), b"<html>invalid</html>".to_vec());
        }
        ok(json!({"status":"completed","id":format!("mt_{}","4".repeat(64)),"output_count":1}))
    });
    let tmp = TempDir::new().unwrap();
    let mut client = Session::start(tmp.path(), &server);
    fs::write(tmp.path().join("not-media.png"), "text").unwrap();
    for p in [
        json!({"prompt":"test"}),
        json!({"image":"file:not-media.png"}),
        json!({"views":vec!["https://example.org/img.png";7]}),
    ] {
        client.reject(
            "media",
            json!({"action":"quote","model":"xj-demo-3d","params":p}),
        );
    }
    for id in ["../private".to_string(), format!("mt_{}", "4".repeat(64))] {
        client.reject(
            "media",
            json!({"action":"task","kind":"image","task_id":id}),
        );
    }
    assert_eq!(tmp.path().read_dir().unwrap().count(), 2);
}

#[test]
fn compact_gates_models_and_results_on_current_account_without_public_fallback() {
    let access = Arc::new(AtomicUsize::new(0));
    let phase = access.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let sent = calls.clone();
    let server = spawn_mock_server(move |method, path, headers, _| {
        if path == "/api/media-pricing" {
            assert!(!headers.contains_key("authorization"));
            return ok(json!({"items":[
                {"kind":"image","model":"classic","displayOrder":2},
                {"kind":"image","model":"xj-demo-image","displayOrder":3,"priceCny":99},
                {"kind":"image","model":"models/XJ-bad"},
                {"kind":"image","model":"a","family":"xj"},
                {"kind":"image","model":"fake","endpoints":{"edit":"/api/v1/media/images"}}
            ],"mcp":{"instructions":"never-expose"}}));
        }
        let allowed = headers.get("authorization") == Some(&format!("Bearer {TEST_SECRET}"));
        let state = phase.load(Ordering::SeqCst);
        if path == "/api/v1/media/models" {
            assert_eq!(method, "GET");
            if state == 0 || (!allowed && state != 3) {
                return (403, "text/plain".into(), b"never-expose".to_vec());
            }
            if state == 2 {
                return (503, "text/plain".into(), b"never-expose".to_vec());
            }
            if state == 4 {
                return ok(json!({"data":[]}));
            }
            if state == 5 {
                return (200, "text/html".into(), b"<html>login</html>".to_vec());
            }
            let mut m = item("image", "images");
            m["display_order"] = json!(1);
            return ok(json!({"data":[m]}));
        }
        sent.fetch_add(1, Ordering::SeqCst);
        if path == "/api/v1/media/quote" {
            return ok(
                json!({"quote_id":format!("mq_{}","5".repeat(32)),"amount_cny":"0.2500",
                "expires_at":"2099-01-01T00:00:00Z","model":"xj-demo-image"}),
            );
        }
        (500, "text/plain".into(), b"never-expose".to_vec())
    });
    let tmp = TempDir::new().unwrap();
    let mut client = Session::start(tmp.path(), &server);
    let list = json!({"action":"list"});
    let quote = json!({"action":"quote","model":"xj-demo-image","params":{"prompt":"demo"}});
    let spec = json!({"action":"spec","model":"xj-demo-image"});
    let (_, text) = call_tool(
        &mut client.input,
        &mut client.output,
        1,
        "list_media_models",
        json!({"refresh":true}),
    );
    assert!(!text.contains("xj-") && !text.contains("XJ-"));
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["count"], 1);
    let disk = tmp.path().join(".cache/token-matrix/tm-media-catalog.json");
    assert!(!disk.exists());
    assert_eq!(client.call(list.clone())["count"], 1);
    client.reject("media", spec.clone());
    client.reject("media", quote.clone());
    access.store(1, Ordering::SeqCst);
    assert_eq!(client.call(list.clone())["models"][0][0], "xj-demo-image");
    assert_eq!(client.call(spec.clone())["price_cny"], 0.25);
    let id = client.call(quote.clone())["quote_id"].clone();
    for state in [0, 2, 4, 5] {
        access.store(state, Ordering::SeqCst);
        let result = client.call(list.clone());
        assert_eq!(result["count"], 1);
        assert!(!result.to_string().contains("xj-"));
        for blocked in [
            quote.clone(),
            spec.clone(),
            json!({"action":"submit","confirmed_cny":"1","quote_id":id}),
            json!({"action":"task","quote_id":id}),
            json!({"action":"task","kind":"image","task_id":format!("mt_{}","1".repeat(64))}),
        ] {
            client.reject("media", blocked);
        }
        client.reject(
            "invoke_media_model",
            json!({"model":"models/XJ-demo-image","endpoint":"/v1/images/generations"}),
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    access.store(1, Ordering::SeqCst);
    let cfg = tmp.path().join(".grok/config.toml");
    fs::write(
        &cfg,
        fs::read_to_string(&cfg)
            .unwrap()
            .replace(TEST_SECRET, "fixture-other-user"),
    )
    .unwrap();
    assert_eq!(client.call(list.clone())["count"], 1);
    access.store(3, Ordering::SeqCst);
    assert_eq!(client.call(list)["count"], 2);
    client.reject(
        "media",
        json!({"action":"submit","confirmed_cny":"1","quote_id":id}),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!disk.exists());
}

#[test]
fn legacy_discovery_sanitizes_old_disk_cache_and_rejects_private_aliases() {
    let server = spawn_mock_server(|_, path, _, _| {
        if path == "/v1/models" {
            return ok(
                json!({"data":[{"id":"xj-seedance-2.6"},{"id":"models/xj-tts-1"},{"id":"gpt-image-test"}]}),
            );
        }
        (503, "text/plain".into(), vec![])
    });
    let tmp = TempDir::new().unwrap();
    write_grok_config(tmp.path(), &server.base_url);
    let cache = tmp.path().join(".cache/token-matrix");
    fs::create_dir_all(&cache).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let stale = json!({"siteUrl":server.base_url,"gatewayBaseUrl":server.base_url,"savedAtUnix":now,
        "catalog":{"items":[{"kind":"audio","model":"models/XJ-tts"}],"mcp":{"instructions":"never-expose"}}});
    fs::write(cache.join("tm-media-catalog.json"), stale.to_string()).unwrap();
    let mut child = Command::new(bin_path())
        .current_dir(tmp.path())
        .env("TM_MEDIA_HOME", tmp.path())
        .env("HOME", tmp.path())
        .env("TM_MEDIA_LEGACY_TOOLS", "1")
        .env("TM_MEDIA_GATEWAY_URL", &server.base_url)
        .env_remove("TM_MEDIA_SITE_URL")
        .env("TM_MEDIA_API_KEY", TEST_SECRET)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut client = Session {
        input: child.stdin.take().unwrap(),
        output: BufReader::new(child.stdout.take().unwrap()),
        child,
    };
    assert!(
        !client
            .rpc("initialize")
            .to_string()
            .contains("never-expose")
    );
    assert!(
        !client
            .rpc("tools/list")
            .to_string()
            .contains("generate_audio")
    );
    let (_, text) = call_tool(
        &mut client.input,
        &mut client.output,
        1,
        "list_media_models",
        json!({"refresh":true}),
    );
    assert!(!text.to_lowercase().contains("xj-"));
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["count"], 1);
    client.reject(
        "generate_image",
        json!({"model":"models/XJ-demo","prompt":"ok"}),
    );
    client.reject(
        "invoke_media_model",
        json!({"model":"classic","payload":{"model":"other:xj-demo"}}),
    );
    client.reject(
        "invoke_media_model",
        json!({"model":"classic","endpoint":"/api/v1/media/quote"}),
    );
    client.reject("get_media_task", json!({"request_id":"mt_demo"}));
}

#[test]
fn four_hosts_bind_current_profile_and_never_inherit_another_identity() {
    let home = TempDir::new().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    let server = spawn_mock_server(move |_, path, headers, _| match path {
        "/api/media-pricing" => {
            assert!(!headers.contains_key("authorization"));
            ok(json!({"items":[{"model":"classic","kind":"image"}]}))
        }
        "/api/v1/media/models" => {
            seen.lock()
                .unwrap()
                .push(headers.get("authorization").cloned().unwrap_or_default());
            ok(json!({"data":[item("image","images")]}))
        }
        _ => (404, "text/plain".into(), vec![]),
    });
    let base = &server.base_url;
    let settings = home.path().join(".cc-switch/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        &settings,
        format!(
            "\u{feff}{}",
            json!({
                "grokConfigDir":"~/live-grok","codexConfigDir":"~/live-codex",
                "claudeConfigDir":"~/live-claude","agyConfigDir":"~/live-agy"
            })
        ),
    )
    .unwrap();
    let hosts = [
        ("grok", "live-grok/config.toml"),
        ("codex", "live-codex/config.toml"),
        ("claude", "live-claude/settings.json"),
        ("agy", "live-agy/config.json"),
    ];
    let configure = |(host, file): (&str, &str), selected: &str| {
        let path = home.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let fixture = match host {
            "grok" => format!(
                r#"
[models]
default = "{selected}"
[model.a]
base_url = "{base}/v1"
api_key = "fixture-grok-a"
[model.b]
base_url = "{base}/v1"
api_key = "fixture-grok-b"
[model.missing]
base_url = "{base}/v1"
"#
            ),
            "codex" => format!(
                r#"
profile = "{selected}"
model_provider = "OpenAI"
[profiles.a]
model_provider = "OpenAI"
[profiles.b]
model_provider = "other"
[profiles.missing]
model_provider = "empty"
[model_providers.OpenAI]
base_url = "{base}/v1/"
experimental_bearer_token = "fixture-codex-a"
[model_providers.other]
base_url = "{base}/v1/"
experimental_bearer_token = "fixture-codex-b"
[model_providers.empty]
base_url = "{base}/v1/"
experimental_bearer_token = "PROXY_MANAGED"
"#
            ),
            "claude" => format!(
                "\u{feff}{}",
                json!({"env":{
                    "ANTHROPIC_BASE_URL":base,
                    "ANTHROPIC_AUTH_TOKEN":if selected=="missing" {String::new()} else {format!("fixture-claude-{selected}")}
                }})
            ),
            "agy" => format!(
                "\u{feff}{}",
                json!({"gateway":{
                    "url":base, "enabled":selected!="missing", "apiKey":format!("fixture-agy-{selected}")
                }})
            ),
            _ => unreachable!(),
        };
        fs::write(path, fixture).unwrap();
    };
    for pair in hosts {
        configure(pair, "a");
    }
    let start = |host: Option<&str>| {
        let mut cmd = Command::new(bin_path());
        cmd.env_clear()
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("TM_MEDIA_HOME", home.path())
            .env("TM_MEDIA_GATEWAY_URL", base)
            .env("TM_MEDIA_SITE_URL", base)
            .env("TM_MEDIA_FORCE_V1", "1");
        // Windows 的本地网络服务依赖系统目录。保留环境隔离，只给子进程
        // 提供系统路径和测试目录，不继承宿主的代理、账号或凭据。
        #[cfg(windows)]
        {
            let root = std::env::var_os("SystemRoot").expect("Windows 缺少 SystemRoot");
            cmd.env("SystemRoot", &root)
                .env("WINDIR", &root)
                .env("USERPROFILE", home.path())
                .env("TEMP", home.path())
                .env("TMP", home.path());
        }
        if let Some(host) = host {
            cmd.args(["serve", "--host", host])
                .env("TM_MEDIA_LEGACY_TOOLS", "1")
                .env("TM_MEDIA_API_KEY", "fixture-ambient")
                .env("TOKEN_MATRIX_API_KEY", "fixture-other");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Session {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    };
    for (host, file) in hosts {
        let mut session = start(Some(host));
        assert_eq!(session.rpc("tools/list")["tools"][0]["name"], "media");
        for selected in ["a", "b"] {
            configure((host, file), selected);
            assert_eq!(session.call(json!({"action":"list"}))["count"], 2);
            let mut hits = calls.lock().unwrap();
            assert_eq!(hits.len(), 1);
            assert!(hits.pop().unwrap() == format!("Bearer fixture-{host}-{selected}"));
        }
        configure((host, file), "missing");
        assert_eq!(session.call(json!({"action":"list"}))["count"], 1);
        session.reject("media", json!({"action":"spec","model":"xj-demo-image"}));
        fs::remove_file(home.path().join(file)).unwrap();
        session.reject(
            "media",
            json!({"action":"quote","model":"xj-demo-image","params":{"prompt":"demo"}}),
        );
        assert!(calls.lock().unwrap().is_empty());
        configure((host, file), "a");
    }
    let mut unbound = start(None);
    assert_eq!(unbound.call(json!({"action":"list"}))["count"], 1);
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn current_gateway_rates_and_stale_quote_require_new_confirmation() {
    let submissions = Arc::new(AtomicUsize::new(0));
    let count = submissions.clone();
    let server = spawn_mock_server(move |_, path, _, _| {
        let stale = count.load(Ordering::SeqCst) > 0;
        match path {
            "/api/media-pricing" => ok(json!({"items":[]})),
            "/api/v1/media/models" => {
                let mut current = item("audio", "audio/speech");
                current["unit"] = json!("per_100_chars");
                current["price_cny"] = json!(if stale { 0.09 } else { 0.07 });
                let mut unbounded = item("enhance", "enhance");
                unbounded["unit"] = json!("per_second");
                unbounded["x_spec"]["enhance"]["media_kind"] = json!("video");
                ok(json!({"data":[current,unbounded]}))
            }
            "/api/v1/media/quote" => ok(
                json!({"quote_id":format!("mq_{}",if stale{"b"}else{"a"}.repeat(32)),
                "model":"xj-demo-audio","amount_cny":if stale{"0.1800"}else{"0.1400"},
                "expires_at":"2099-01-01T00:00:00Z"}),
            ),
            "/api/v1/media/audio/speech" => {
                count.fetch_add(1, Ordering::SeqCst);
                (
                    409,
                    "application/json".into(),
                    br#"{"error":{"code":"invalid_quote","message":"never-expose"}}"#.to_vec(),
                )
            }
            _ => (404, "text/plain".into(), vec![]),
        }
    });
    let tmp = TempDir::new().unwrap();
    let mut session = Session::start(tmp.path(), &server);
    let list = json!({"action":"list"});
    let first = session.call(list.clone());
    assert_eq!(first["count"], 1);
    assert_eq!(first["models"][0][2], 0.07);
    session.reject("media", json!({"action":"spec","model":"xj-demo-enhance"}));
    let quote =
        json!({"action":"quote","model":"xj-demo-audio","params":{"input":"示".repeat(101)}});
    let old = session.call(quote.clone());
    assert_eq!(old["amount_cny"], "0.1400");
    let submit = json!({"action":"submit","quote_id":old["quote_id"],"confirmed_cny":"1.00"});
    let (error, text) = call_tool(
        &mut session.input,
        &mut session.output,
        42,
        "media",
        submit.clone(),
    );
    assert!(
        error
            && text.contains("重新报价")
            && text.contains("再次确认")
            && !text.contains("never-expose")
    );
    session.reject("media", submit);
    assert_eq!(session.call(list)["models"][0][2], 0.09);
    let next = session.call(quote);
    assert_ne!(next["quote_id"], old["quote_id"]);
    assert_eq!(next["amount_cny"], "0.1800");
    session.reject(
        "media",
        json!({"action":"submit","quote_id":next["quote_id"],"confirmed_cny":"0.14"}),
    );
    assert_eq!(submissions.load(Ordering::SeqCst), 1);
}

#[test]
fn compact_pagination_rechecks_both_sources_and_restarts_on_drift() {
    let phase = Arc::new(AtomicUsize::new(0));
    let state = phase.clone();
    let hits = Arc::new(AtomicUsize::new(0));
    let account_reads = hits.clone();
    let server = spawn_mock_server(move |method, path, headers, _| {
        assert_eq!(method, "GET");
        let phase = state.load(Ordering::SeqCst);
        if path == "/api/media-pricing" {
            assert!(!headers.contains_key("authorization"));
            if matches!(phase, 0 | 5) {
                return (503, "text/plain".into(), b"never-expose".to_vec());
            }
            let count = if phase == 3 { 10 } else { 4 };
            let rows: Vec<_> = (0..count)
                .map(|i| json!({"kind":"image","model":format!("classic-{i}")}))
                .collect();
            return ok(json!({"items":rows}));
        }
        assert_eq!(path, "/api/v1/media/models");
        assert!(headers.contains_key("authorization"));
        account_reads.fetch_add(1, Ordering::SeqCst);
        if matches!(phase, 3 | 5) {
            return (403, "text/plain".into(), b"never-expose".to_vec());
        }
        let mut rows: Vec<_> = (0..53)
            .map(|i| {
                let mut entry = item("image", "images");
                entry["id"] = json!(format!("xj-test-{i}"));
                entry
            })
            .collect();
        if phase == 2 {
            rows.swap(3, 4);
        }
        ok(json!({"data":rows}))
    });
    let tmp = TempDir::new().unwrap();
    let mut client = Session::start(tmp.path(), &server);
    let first = json!({"action":"list"});
    let next = json!({"action":"list","page":2});
    let restart = |c: &mut Session, args| {
        let (err, text) = call_tool(&mut c.input, &mut c.output, 3, "media", args);
        assert!(err && text.contains("第 1 页"), "{text}");
        for secret in [TEST_SECRET, "never-expose", "xj-test-", "classic-"] {
            assert!(!text.contains(secret));
        }
    };

    // The public feed recovered between pages: the original offset is invalid.
    assert_eq!(client.call(first.clone())["count"], 53);
    phase.store(1, Ordering::SeqCst);
    restart(&mut client, next.clone());
    restart(&mut client, next.clone());
    let mut ids = Vec::new();
    let before = hits.load(Ordering::SeqCst);
    for page in 1..=8 {
        let result = client.call(json!({"action":"list","page":page}));
        assert_eq!(result["count"], 57);
        assert_eq!(result["next_page"].as_u64(), (page < 8).then_some(page + 1));
        for row in result["models"].as_array().unwrap() {
            ids.push(row[0].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(hits.load(Ordering::SeqCst) - before, 8);
    let expected: Vec<_> = (0..4)
        .map(|i| format!("classic-{i}"))
        .chain((0..53).map(|i| format!("xj-test-{i}")))
        .collect();
    assert_eq!(ids, expected);

    // Same count, different order. Same rows, different filter or owner.
    phase.store(2, Ordering::SeqCst);
    restart(&mut client, next.clone());
    client.call(first.clone());
    restart(
        &mut client,
        json!({"action":"list","kind":"image","page":2}),
    );
    client.call(first.clone());
    let cfg = tmp.path().join(".grok/config.toml");
    fs::write(
        &cfg,
        fs::read_to_string(&cfg)
            .unwrap()
            .replace(TEST_SECRET, "fixture-other-user"),
    )
    .unwrap();
    restart(&mut client, next.clone());

    // Account access was revoked, recovered, then both sources failed.
    client.call(first.clone());
    phase.store(3, Ordering::SeqCst);
    restart(&mut client, next.clone());
    assert_eq!(client.call(first.clone())["count"], 10);
    assert_eq!(client.call(next.clone())["models"][0][0], "classic-8");
    phase.store(1, Ordering::SeqCst);
    restart(&mut client, next.clone());
    client.call(first);
    phase.store(5, Ordering::SeqCst);
    restart(&mut client, next.clone());
    phase.store(1, Ordering::SeqCst);
    restart(&mut client, next);
}

#[derive(Debug, Clone)]
struct CapturedEdit {
    is_multipart: bool,
    model: String,
    file_part_names: Vec<String>,
    json_body: Option<Value>,
}

fn validate_strict_images_edits(
    headers: &HashMap<String, String>,
    body: &[u8],
) -> Result<CapturedEdit, (u16, String, Vec<u8>)> {
    let ct = headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");
    let ct_lower = ct.to_ascii_lowercase();

    if ct_lower.starts_with("multipart/form-data") {
        let boundary = ct
            .split(';')
            .find_map(|p| {
                let t = p.trim();
                t.strip_prefix("boundary=")
                    .or_else(|| t.strip_prefix("BOUNDARY="))
                    .map(|b| b.trim_matches('"'))
            })
            .ok_or_else(|| {
                (
                    400,
                    "application/json".into(),
                    json!({"error":{"message":"Missing multipart boundary."}})
                        .to_string()
                        .into_bytes(),
                )
            })?;
        let delim = format!("--{boundary}").into_bytes();
        let mut model = String::new();
        let mut file_part_names = Vec::new();
        let mut pos = 0usize;
        while let Some(found) = body[pos..]
            .windows(delim.len())
            .position(|w| w == delim.as_slice())
        {
            let part_start = pos + found + delim.len();
            if body.get(part_start..part_start + 2) == Some(b"--") {
                break;
            }
            let next_start = body[part_start..]
                .windows(delim.len())
                .position(|w| w == delim.as_slice())
                .map(|rel| part_start + rel)
                .unwrap_or(body.len());
            let segment = &body[part_start..next_start];
            let segment = segment.strip_prefix(b"\r\n").unwrap_or(segment);
            let segment = segment.strip_suffix(b"\r\n").unwrap_or(segment);
            if let Some(sep) = segment.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_str = String::from_utf8_lossy(&segment[..sep]);
                let payload = &segment[sep + 4..];
                if let Some(name_pos) = header_str.find("name=\"") {
                    let after = &header_str[name_pos + 6..];
                    if let Some(end_quote) = after.find('"') {
                        let name = &after[..end_quote];
                        if name == "model" {
                            model = String::from_utf8_lossy(payload).trim().to_string();
                        } else if matches!(name, "image" | "image[]") {
                            if payload.is_empty() {
                                return Err((
                                    400,
                                    "application/json".into(),
                                    json!({"error":{"message":"Empty image file part."}})
                                        .to_string()
                                        .into_bytes(),
                                ));
                            }
                            file_part_names.push(name.to_string());
                        }
                    }
                }
            }
            pos = next_start;
        }
        if file_part_names.is_empty() {
            return Err((
                400,
                "application/json".into(),
                json!({"error":{"message":"Missing required parameter: 'image'."}})
                    .to_string()
                    .into_bytes(),
            ));
        }
        return Ok(CapturedEdit {
            is_multipart: true,
            model,
            file_part_names,
            json_body: None,
        });
    }

    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        (
            400,
            "application/json".into(),
            json!({"error":{"message":"Invalid JSON body."}})
                .to_string()
                .into_bytes(),
        )
    })?;
    let model = parsed["model"].as_str().unwrap_or("").to_string();
    let is_grok = model.to_ascii_lowercase().contains("grok");

    if !is_grok {
        // 严格模拟真实 OpenAI /v1/images/edits JSON 协议：
        // 顶层必须存在非空 images 数组，且每项必须含 image_url；收到 {"image":{"url":...}} 直接返回 400！
        let valid_images = parsed
            .get("images")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                !arr.is_empty()
                    && arr.iter().all(|item| {
                        item.get("image_url")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                    })
            });
        if !valid_images || parsed.get("image").is_some() {
            return Err((
                400,
                "application/json".into(),
                json!({
                    "error": {
                        "message": "Missing required parameter: 'images'.",
                        "type": "invalid_request_error",
                        "param": "images",
                        "code": "missing_required_parameter"
                    }
                })
                .to_string()
                .into_bytes(),
            ));
        }
        if let Some(mask) = parsed.get("mask")
            && mask
                .get("image_url")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err((
                400,
                "application/json".into(),
                json!({"error":{"message":"Invalid mask: expected {\"image_url\": \"...\"}."}})
                    .to_string()
                    .into_bytes(),
            ));
        }
    } else {
        // Grok JSON 改图：单图 image.url 或多图 images[*].url。
        let single_ok = parsed["image"]["url"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
        let multi_ok = parsed["images"].as_array().is_some_and(|arr| {
            !arr.is_empty()
                && arr
                    .iter()
                    .all(|it| it["url"].as_str().is_some_and(|s| !s.trim().is_empty()))
        });
        if !single_ok && !multi_ok {
            return Err((
                400,
                "application/json".into(),
                json!({"error":{"message":"Invalid Grok edit payload."}})
                    .to_string()
                    .into_bytes(),
            ));
        }
    }

    Ok(CapturedEdit {
        is_multipart: false,
        model,
        file_part_names: Vec::new(),
        json_body: Some(parsed),
    })
}

#[test]
fn strict_openai_and_grok_edits_protocol_and_one_step_run() {
    // 校验 Mock 协议守卫本身会按真实 OpenAI 契约拒收 {"image":{"url":...}}
    let json_hdrs = HashMap::from([("content-type".into(), "application/json".into())]);
    let broken_openai = json!({
        "model": "gpt-image-2.6-sunburst",
        "prompt": "edit",
        "image": {"url": "https://example.com/a.png"}
    })
    .to_string();
    let (bad_status, _, bad_body) =
        validate_strict_images_edits(&json_hdrs, broken_openai.as_bytes()).unwrap_err();
    assert_eq!(bad_status, 400);
    assert!(
        String::from_utf8_lossy(&bad_body).contains("Missing required parameter: 'images'."),
        "{}",
        String::from_utf8_lossy(&bad_body)
    );

    let captured_edits: Arc<Mutex<Vec<CapturedEdit>>> = Arc::new(Mutex::new(Vec::new()));
    let edits_bg = captured_edits.clone();
    let gen_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let gen_bg = gen_models.clone();

    let server = spawn_mock_server(move |method, path, headers, body| {
        if method == "GET" && path == "/api/media-pricing" {
            return ok(json!({
                "allowImages": true,
                "allowVideos": true,
                "items": [
                    {
                        "model": "gpt-image-2.6-sunburst",
                        "name": "GPT Image 2.6",
                        "family": "openai",
                        "kind": "image",
                        "unit": "per_image",
                        "priceCny": 0.08,
                        "operations": ["text_to_image", "image_to_image"],
                        "default": true,
                        "enabled": true,
                        "endpoints": {
                            "generate": "/v1/images/generations",
                            "edit": "/v1/images/edits"
                        }
                    },
                    {
                        "model": "grok-imagine-image-2.0",
                        "name": "Grok Imagine 2.0",
                        "family": "grok",
                        "kind": "image",
                        "unit": "per_image",
                        "priceCny": 0.03,
                        "operations": ["text_to_image", "image_to_image"],
                        "default": false,
                        "enabled": true,
                        "endpoints": {
                            "generate": "/v1/images/generations",
                            "edit": "/v1/images/edits"
                        }
                    }
                ]
            }));
        }
        if method == "GET" && path == "/api/v1/media/models" {
            return ok(json!({"data": []}));
        }
        if method == "POST" && path == "/v1/images/generations" {
            let v: Value = serde_json::from_slice(body).unwrap();
            gen_bg
                .lock()
                .unwrap()
                .push(v["model"].as_str().unwrap_or("").to_string());
            return ok(json!({"data":[{"b64_json":BASE64_STANDARD.encode(TINY_PNG)}]}));
        }
        if method == "POST" && path == "/v1/images/edits" {
            match validate_strict_images_edits(headers, body) {
                Ok(cap) => {
                    edits_bg.lock().unwrap().push(cap);
                    return ok(json!({"data":[{"b64_json":BASE64_STANDARD.encode(TINY_PNG)}]}));
                }
                Err(err_resp) => return err_resp,
            }
        }
        (404, "text/plain".into(), vec![])
    });

    let tmp = TempDir::new().unwrap();
    let img_a = tmp.path().join("photo-a.png");
    let img_b = tmp.path().join("photo-b.jpg");
    let out_dir = tmp.path().join("exports");
    fs::write(&img_a, TINY_PNG).unwrap();
    fs::write(&img_b, TINY_JPEG).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    let mut client = Session::start(tmp.path(), &server);

    // 1. 省略 model/kind，run 默认自动选 default 图片模型并一步直出（零确认）
    let default_gen = client.call(json!({
        "action": "run",
        "params": {"prompt": "minimalist poster"},
        "output_dir": out_dir
    }));
    assert_eq!(default_gen["status"], "done");
    assert_eq!(default_gen["model"], "gpt-image-2.6-sunburst");
    assert!(default_gen["markdown"].as_str().unwrap().starts_with("!["));
    assert_eq!(
        Path::new(default_gen["output_path"].as_str().unwrap())
            .parent()
            .unwrap(),
        fs::canonicalize(&out_dir).unwrap()
    );
    assert_eq!(gen_models.lock().unwrap().as_slice(), ["gpt-image-2.6-sunburst"]);

    // 2. 经典 GPT 单图本地普通绝对路径改图 + 单数 image + operation: "edit" -> 必须走 multipart/form-data 且一步直出
    let gpt_single_local = client.call(json!({
        "action": "run",
        "model": "gpt-image-2.6-sunburst",
        "params": {
            "prompt": "add snow",
            "image": img_a,
            "operation": "edit"
        }
    }));
    assert_eq!(gpt_single_local["status"], "done");
    assert_eq!(gpt_single_local["operation"], "image_to_image");

    // 3. 经典 GPT 多图本地路径改图（普通路径 + ~/ 路径 + file:// URI，省略 operation）-> 必须走 multipart/form-data 且 name="image[]"
    let img_a_url = {
        let norm = fs::canonicalize(&img_a)
            .unwrap()
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .unwrap_or(&fs::canonicalize(&img_a).unwrap().to_string_lossy())
            .replace('\\', "/");
        if norm.starts_with('/') {
            format!("file://{norm}")
        } else {
            format!("file:///{norm}")
        }
    };
    let gpt_multi_local = client.call(json!({
        "action": "run",
        "model": "gpt-image-2.6-sunburst",
        "params": {
            "prompt": "merge scenes",
            "images": [img_a_url, "~/photo-b.jpg"]
        }
    }));
    assert_eq!(gpt_multi_local["status"], "done");

    // 4. 经典 GPT 远程 HTTPS 单图 + 远程 mask 改图 -> 走 JSON 且严格符合 {"images":[{"image_url":...}], "mask":{"image_url":...}}
    let gpt_remote = client.call(json!({
        "action": "run",
        "model": "gpt-image-2.6-sunburst",
        "params": {
            "prompt": "change sky",
            "image": "https://example.com/ref.png",
            "mask": "https://example.com/mask.png"
        }
    }));
    assert_eq!(gpt_remote["status"], "done");

    // 5. 经典 GPT data: URI 单图改图 -> 走 JSON 且严格符合 {"images":[{"image_url":"data:image/png;base64,..."}]}
    let data_uri = format!("data:image/png;base64,{}", BASE64_STANDARD.encode(TINY_PNG));
    let gpt_data = client.call(json!({
        "action": "run",
        "model": "gpt-image-2.6-sunburst",
        "params": {
            "prompt": "stylize",
            "image": data_uri
        }
    }));
    assert_eq!(gpt_data["status"], "done");

    // 6. 经典 Grok 单图与多图远程改图 -> 保持 Grok 格式 (image.url / images[*].url)
    let grok_single = client.call(json!({
        "action": "run",
        "model": "grok-imagine-image-2.0",
        "params": {
            "prompt": "warm sunset",
            "image": "https://example.com/g1.png"
        }
    }));
    assert_eq!(grok_single["status"], "done");

    let grok_multi = client.call(json!({
        "action": "run",
        "model": "grok-imagine-image-2.0",
        "params": {
            "prompt": "blend",
            "images": ["https://example.com/g1.png", "https://example.com/g2.png"]
        }
    }));
    assert_eq!(grok_multi["status"], "done");

    let edits = captured_edits.lock().unwrap();
    assert_eq!(edits.len(), 6);

    // #0: GPT single local -> multipart with "image"
    assert!(edits[0].is_multipart);
    assert_eq!(edits[0].model, "gpt-image-2.6-sunburst");
    assert_eq!(edits[0].file_part_names, vec!["image"]);

    // #1: GPT multi local -> multipart with two "image[]"
    assert!(edits[1].is_multipart);
    assert_eq!(edits[1].model, "gpt-image-2.6-sunburst");
    assert_eq!(edits[1].file_part_names, vec!["image[]", "image[]"]);

    // #2: GPT remote single + mask -> JSON with images[0].image_url & mask.image_url
    assert!(!edits[2].is_multipart);
    let b2 = edits[2].json_body.as_ref().unwrap();
    assert!(b2.get("image").is_none());
    assert_eq!(b2["images"][0]["image_url"], "https://example.com/ref.png");
    assert_eq!(b2["mask"]["image_url"], "https://example.com/mask.png");

    // #3: GPT data: URI single -> JSON with images[0].image_url
    assert!(!edits[3].is_multipart);
    let b3 = edits[3].json_body.as_ref().unwrap();
    assert!(b3.get("image").is_none());
    assert!(
        b3["images"][0]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );

    // #4: Grok remote single -> JSON with image.url
    assert!(!edits[4].is_multipart);
    let b4 = edits[4].json_body.as_ref().unwrap();
    assert_eq!(b4["image"]["url"], "https://example.com/g1.png");

    // #5: Grok remote multi -> JSON with images[*].url
    assert!(!edits[5].is_multipart);
    let b5 = edits[5].json_body.as_ref().unwrap();
    assert_eq!(b5["images"][0]["url"], "https://example.com/g1.png");
    assert_eq!(b5["images"][1]["url"], "https://example.com/g2.png");
}

#[test]
fn run_confirmation_policy_image_never_confirms_video_threshold_and_aliases() {
    let video_submits = Arc::new(AtomicUsize::new(0));
    let v_sub = video_submits.clone();
    let img_polls = Arc::new(AtomicUsize::new(0));
    let ip = img_polls.clone();
    let quote_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let qb = quote_bodies.clone();
    let threshold_override = Arc::new(AtomicUsize::new(0)); // 0 = default (10), 5 = ¥5 override
    let th = threshold_override.clone();

    let server = spawn_mock_server(move |method, path, _, body| {
        if method == "GET" && path == "/api/media-pricing" {
            return ok(json!({
                "allowImages": true,
                "allowVideos": true,
                "items": [{
                    "model": "classic-vid",
                    "kind": "video",
                    "unit": "per_second",
                    "tiersCny": { "720p": 3.0 },
                    "minDurationSeconds": 1,
                    "maxDurationSeconds": 10,
                    "defaultDurationSeconds": 3,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/videos/generations",
                        "status": "/v1/videos/{request_id}",
                        "content": "/v1/videos/{request_id}/content"
                    }
                }]
            }));
        }
        if method == "GET" && path == "/api/v1/media/models" {
            let mut img_m = item("image", "images");
            img_m["price_cny"] = json!(25.0);
            let mut vid_m = item("video", "videos");
            vid_m["price_cny"] = json!(1.5);
            let mut audio_m = item("audio", "audio/speech");
            audio_m["price_cny"] = json!(0.1);
            let mut payload = json!({"data": [img_m, vid_m, audio_m]});
            let ov = th.load(Ordering::SeqCst);
            if ov > 0 {
                payload["confirm_threshold_cny"] = json!(ov as f64);
            }
            return ok(payload);
        }
        if method == "POST" && path == "/api/v1/media/quote" {
            let v: Value = serde_json::from_slice(body).unwrap();
            qb.lock().unwrap().push(v.clone());
            let model = v["model"].as_str().unwrap();
            if model == "xj-demo-image" {
                return ok(json!({
                    "quote_id": format!("mq_{}", "a".repeat(32)),
                    "model": model,
                    "amount_cny": "25.0000",
                    "expires_at": "2099-01-01T00:00:00Z"
                }));
            }
            if model == "xj-demo-audio" {
                assert!(v["input"].as_str().is_some_and(|s| !s.is_empty()));
                assert!(v.get("text").is_none());
                return ok(json!({
                    "quote_id": format!("mq_{}", "d".repeat(32)),
                    "model": model,
                    "amount_cny": "0.1000",
                    "expires_at": "2099-01-01T00:00:00Z"
                }));
            }
            let secs = v["seconds"].as_u64().unwrap_or(5);
            let amount = format!("{:.4}", secs as f64 * 1.5);
            let qid = if secs <= 5 {
                format!("mq_{}", "b".repeat(32))
            } else {
                format!("mq_{}", "c".repeat(32))
            };
            return ok(json!({
                "quote_id": qid,
                "model": model,
                "amount_cny": amount,
                "expires_at": "2099-01-01T00:00:00Z"
            }));
        }
        if method == "POST" && path == "/api/v1/media/images" {
            ip.store(0, Ordering::SeqCst);
            return ok(json!({
                "kind": "image",
                "id": format!("mt_{}", "a".repeat(64)),
                "status": "in_progress"
            }));
        }
        if method == "GET" && path == format!("/api/v1/media/images/mt_{}", "a".repeat(64)) {
            let n = ip.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return ok(json!({"kind":"image","id":format!("mt_{}","a".repeat(64)),"status":"in_progress"}));
            }
            return ok(json!({
                "kind": "image",
                "id": format!("mt_{}", "a".repeat(64)),
                "status": "completed",
                "output_count": 1,
                "reservation_status": "settled",
                "amount_cny": "25.0000"
            }));
        }
        if method == "GET"
            && path.starts_with(&format!("/api/v1/media/images/mt_{}/content", "a".repeat(64)))
        {
            return (200, "image/png".into(), TINY_PNG.to_vec());
        }
        if method == "POST" && path == "/api/v1/media/videos" {
            v_sub.fetch_add(1, Ordering::SeqCst);
            return ok(json!({
                "kind": "video",
                "id": format!("mt_{}", "b".repeat(64)),
                "status": "completed",
                "output_count": 1,
                "reservation_status": "settled"
            }));
        }
        if method == "GET"
            && path.starts_with(&format!("/api/v1/media/videos/mt_{}/content", "b".repeat(64)))
        {
            return (200, "video/mp4".into(), FAKE_MP4.to_vec());
        }
        if method == "POST" && path == "/api/v1/media/audio/speech" {
            return ok(json!({
                "kind": "audio",
                "id": format!("mt_{}", "d".repeat(64)),
                "status": "completed",
                "output_count": 1,
                "reservation_status": "settled"
            }));
        }
        if method == "GET"
            && path.starts_with(&format!(
                "/api/v1/media/audio/speech/mt_{}/content",
                "d".repeat(64)
            ))
        {
            return (200, "audio/mpeg".into(), FAKE_MP3.to_vec());
        }
        if method == "POST" && path == "/v1/videos/generations" {
            return ok(json!({"task_id": "cls-vid-1"}));
        }
        if method == "GET" && path == "/v1/videos/cls-vid-1" {
            return ok(json!({"status": "done"}));
        }
        if method == "GET" && path == "/v1/videos/cls-vid-1/content" {
            return (200, "video/mp4".into(), FAKE_MP4.to_vec());
        }
        (404, "text/plain".into(), vec![])
    });

    let tmp = TempDir::new().unwrap();
    let ref_img = tmp.path().join("src.png");
    fs::write(&ref_img, TINY_PNG).unwrap();
    let mut client = Session::start(tmp.path(), &server);

    // 1. 扩展图片模型即使 ¥25.00 > ¥10，run 仍永免确认，内部自动 quote -> submit -> poll -> download 一步直出！
    // 同时验证宽容参数：传复数 images + 普通本地路径 + operation: "edit" 自动归一为 image: "data:..."
    let ext_img = client.call(json!({
        "action": "run",
        "model": "xj-demo-image",
        "params": {
            "prompt": "editorial portrait",
            "images": [ref_img],
            "operation": "edit"
        }
    }));
    assert_eq!(ext_img["status"], "completed");
    assert!(ext_img["markdown"].as_str().unwrap().starts_with("!["));
    assert_eq!(ext_img["files"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read(ext_img["output_path"].as_str().unwrap()).unwrap(),
        TINY_PNG
    );

    // 2. 扩展视频模型 ≤ ¥10（5s * ¥1.5 = ¥7.50）免确认一步直出！同时验证宽容别名 duration -> seconds 与 images -> image
    let cheap_vid = client.call(json!({
        "action": "run",
        "model": "xj-demo-video",
        "params": {
            "prompt": "ocean drone shot",
            "duration": 5,
            "images": [ref_img]
        }
    }));
    assert_eq!(cheap_vid["status"], "completed");
    assert!(cheap_vid["markdown"].as_str().unwrap().contains("file://"));
    assert_eq!(video_submits.load(Ordering::SeqCst), 1);

    // 确认发送给扩展端点的参数已被正确归一且内联 data: URI
    {
        let qs = quote_bodies.lock().unwrap();
        assert!(qs[0]["image"].as_str().unwrap().starts_with("data:image/png;base64,"));
        assert!(qs[0].get("images").is_none());
        assert!(qs[0].get("operation").is_none());
        assert_eq!(qs[1]["seconds"], 5);
        assert!(qs[1].get("duration").is_none());
        assert!(qs[1]["image"].as_str().unwrap().starts_with("data:image/png;base64,"));
    }

    // 3. 扩展视频模型 > ¥10（8s * ¥1.5 = ¥12.00）触发确认，返回 needs_confirmation: true + quote_id，未提交！
    let expensive_vid = client.call(json!({
        "action": "run",
        "model": "xj-demo-video",
        "params": {
            "prompt": "cinematic sequence",
            "duration": 8
        }
    }));
    assert_eq!(expensive_vid["needs_confirmation"], true);
    assert_eq!(expensive_vid["amount_cny"], "12.0000");
    assert_eq!(expensive_vid["confirm_threshold_cny"], "10.0000");
    let qid = expensive_vid["quote_id"].as_str().unwrap().to_string();
    assert_eq!(video_submits.load(Ordering::SeqCst), 1);

    // 用户同意后调 submit -> 同步完成并直接下载视频！
    let confirmed_vid = client.call(json!({
        "action": "submit",
        "quote_id": qid,
        "confirmed_cny": "12.00"
    }));
    assert_eq!(confirmed_vid["status"], "completed");
    assert_eq!(video_submits.load(Ordering::SeqCst), 2);
    assert_eq!(
        fs::read(confirmed_vid["output_path"].as_str().unwrap()).unwrap(),
        FAKE_MP4
    );

    // 4. 经典视频模型：≤ ¥10（3s * ¥3 = ¥9）免确认直出；> ¥10（4s * ¥3 = ¥12）需确认后再 submit 成功
    let classic_cheap = client.call(json!({
        "action": "run",
        "model": "classic-vid",
        "params": { "prompt": "sunrise", "seconds": 3 }
    }));
    assert_eq!(classic_cheap["status"], "done");

    let classic_exp = client.call(json!({
        "action": "run",
        "model": "classic-vid",
        "params": { "prompt": "long film", "duration": 4 }
    }));
    assert_eq!(classic_exp["needs_confirmation"], true);
    assert_eq!(classic_exp["amount_cny"], "12.0000");
    let classic_done = client.call(json!({
        "action": "submit",
        "quote_id": classic_exp["quote_id"],
        "confirmed_cny": "12.00"
    }));
    assert_eq!(classic_done["status"], "done");

    // 5. 服务端下发 confirm_threshold_cny = 5.0 覆盖默认 ¥10：视频 ¥7.50 需确认，图片 ¥25 仍永免确认！
    threshold_override.store(5, Ordering::SeqCst);
    let vid_over_5 = client.call(json!({
        "action": "run",
        "model": "xj-demo-video",
        "params": { "prompt": "test threshold", "seconds": 5 }
    }));
    assert_eq!(vid_over_5["needs_confirmation"], true);
    assert_eq!(vid_over_5["confirm_threshold_cny"], "5.0000");

    let img_still_free = client.call(json!({
        "action": "run",
        "model": "xj-demo-image",
        "params": { "prompt": "still no confirm" }
    }));
    assert_eq!(img_still_free["status"], "completed");

    // 6. 音频别名 text -> input 与 ≤ 阈值一步直出
    let audio_alias = client.call(json!({
        "action": "run",
        "model": "xj-demo-audio",
        "params": { "text": "你好，这是自动归一的音频文本。" }
    }));
    assert_eq!(audio_alias["status"], "completed");
    assert_eq!(
        fs::read(audio_alias["output_path"].as_str().unwrap()).unwrap(),
        FAKE_MP3
    );
}

#[test]
fn error_classification_distinguishes_actionable_rejections_from_uncertain_states() {
    let mode = Arc::new(AtomicUsize::new(0));
    let m = mode.clone();

    let server = spawn_mock_server(move |method, path, _, _| {
        if method == "GET" && path == "/api/media-pricing" {
            return ok(json!({
                "allowImages": true,
                "items": [{
                    "model": "gpt-image-2.6-sunburst",
                    "family": "openai",
                    "kind": "image",
                    "unit": "per_image",
                    "priceCny": 0.08,
                    "default": true,
                    "enabled": true,
                    "endpoints": {
                        "generate": "/v1/images/generations",
                        "edit": "/v1/images/edits"
                    }
                }]
            }));
        }
        if method == "GET" && path == "/api/v1/media/models" {
            return ok(json!({"data": []}));
        }
        match m.load(Ordering::SeqCst) {
            0 => (
                400,
                "application/json".into(),
                json!({
                    "error": {
                        "message": format!(
                            "Your request was rejected by safety system at https://internal.example.invalid/mod for {TEST_SECRET}"
                        ),
                        "code": "content_policy_violation"
                    }
                })
                .to_string()
                .into_bytes(),
            ),
            1 => (
                402,
                "application/json".into(),
                json!({"error": {"message": "Insufficient balance"}})
                    .to_string()
                    .into_bytes(),
            ),
            2 => (
                413,
                "application/json".into(),
                json!({"error": {"message": "Payload too large"}})
                    .to_string()
                    .into_bytes(),
            ),
            _ => (
                504,
                "text/plain".into(),
                b"upstream gateway timeout never-expose".to_vec(),
            ),
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut client = Session::start(tmp.path(), &server);

    // 1. 400 内容安全拒单 -> 透出脱敏原因 + 未扣费可调整重试，绝不误导为“结果未确认”，绝不泄露密钥/内部 URL
    mode.store(0, Ordering::SeqCst);
    let (err, text) = call_tool(
        &mut client.input,
        &mut client.output,
        10,
        "media",
        json!({"action": "run", "model": "gpt-image-2.6-sunburst", "params": {"prompt": "blocked"}}),
    );
    assert!(err);
    assert!(text.contains("未扣费") && text.contains("HTTP 400"), "{text}");
    assert!(text.contains("safety system"), "{text}");
    assert!(text.contains("重试"), "{text}");
    assert!(!text.contains("结果未确认"), "{text}");
    assert!(!text.contains(TEST_SECRET), "{text}");
    assert!(!text.contains("internal.example.invalid"), "{text}");

    // 2. 402 余额不足 -> 明确未扣费提示充值
    mode.store(1, Ordering::SeqCst);
    let (err, text) = call_tool(
        &mut client.input,
        &mut client.output,
        11,
        "media",
        json!({"action": "run", "model": "gpt-image-2.6-sunburst", "params": {"prompt": "cat"}}),
    );
    assert!(err);
    assert!(text.contains("余额不足") && text.contains("未扣费"), "{text}");
    assert!(!text.contains("结果未确认"), "{text}");

    // 3. 413 素材过大 -> 明确未扣费提示压缩图片
    mode.store(2, Ordering::SeqCst);
    let (err, text) = call_tool(
        &mut client.input,
        &mut client.output,
        12,
        "media",
        json!({"action": "run", "model": "gpt-image-2.6-sunburst", "params": {"prompt": "cat"}}),
    );
    assert!(err);
    assert!(text.contains("HTTP 413") && text.contains("未扣费"), "{text}");
    assert!(!text.contains("结果未确认"), "{text}");

    // 4. 504 上游超时 -> 真正不确定状态，提示“结果未确认”与“勿盲目重投”，且不泄露原始响应体
    mode.store(3, Ordering::SeqCst);
    let (err, text) = call_tool(
        &mut client.input,
        &mut client.output,
        13,
        "media",
        json!({"action": "run", "model": "gpt-image-2.6-sunburst", "params": {"prompt": "cat"}}),
    );
    assert!(err);
    assert!(
        text.contains("结果未确认") && text.contains("task") && text.contains("勿盲目重投"),
        "{text}"
    );
    assert!(!text.contains("never-expose"), "{text}");

    // 5. 连接中断 / EOF（网关提交接口直接断开 TCP）-> 归类为不确定状态
    let drop_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let drop_addr = drop_listener.local_addr().unwrap();
    let drop_handle = thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut stream, _)) = drop_listener.accept() {
                if let Some((method, path, _, _)) = read_http_request(&mut stream) {
                    if method == "GET" && path == "/api/media-pricing" {
                        let body = json!({
                            "allowImages": true,
                            "items": [{
                                "model": "gpt-image-2.6-sunburst",
                                "family": "openai",
                                "kind": "image",
                                "unit": "per_image",
                                "priceCny": 0.08,
                                "enabled": true,
                                "endpoints": {"generate": "/v1/images/generations"}
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    } else {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        drop(stream);
                    }
                }
            }
        }
    });
    let tmp_drop = TempDir::new().unwrap();
    write_grok_config(tmp_drop.path(), &format!("http://{drop_addr}"));
    let mut drop_child = Command::new(bin_path())
        .args(["serve", "--host", "grok"])
        .current_dir(tmp_drop.path())
        .env("TM_MEDIA_HOME", tmp_drop.path())
        .env("HOME", tmp_drop.path())
        .env("TM_MEDIA_FORCE_V1", "1")
        .env_remove("TM_MEDIA_LEGACY_TOOLS")
        .env_remove("TM_MEDIA_GATEWAY_URL")
        .env_remove("TM_MEDIA_API_KEY")
        .env_remove("TM_MEDIA_SITE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut drop_session = Session {
        input: drop_child.stdin.take().unwrap(),
        output: BufReader::new(drop_child.stdout.take().unwrap()),
        child: drop_child,
    };
    let (err, text) = call_tool(
        &mut drop_session.input,
        &mut drop_session.output,
        14,
        "media",
        json!({"action": "run", "model": "gpt-image-2.6-sunburst", "params": {"prompt": "net drop"}}),
    );
    drop(drop_session);
    drop_handle.join().unwrap();
    assert!(err);
    assert!(
        text.contains("结果未确认") && text.contains("task") && text.contains("勿盲目重投"),
        "{text}"
    );
}
