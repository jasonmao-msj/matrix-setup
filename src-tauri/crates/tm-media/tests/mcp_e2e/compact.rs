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
            assert_eq!(result["task_id"], "classic:vid-42");
            client.call(
                json!({"action":"task","kind":"video","model":model,"task_id":result["task_id"]}),
            );
            assert!(
                tmp.path()
                    .read_dir()
                    .unwrap()
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|v| v == "mp4"))
            );
        }
    }
    assert_eq!(posted.load(Ordering::SeqCst), 2);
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
            .env("TM_MEDIA_SITE_URL", base);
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
