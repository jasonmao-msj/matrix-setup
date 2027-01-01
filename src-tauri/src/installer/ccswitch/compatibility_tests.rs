//! 全部材料都在临时目录生成。永远不读取真实会话、不打开真实客户端或远程网关。
use super::*;

fn put(path: &Path, value: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}

fn current(home: &Path) -> DocumentMut {
    read_optional_config(&home.join(".codex/config.toml"))
        .unwrap()
        .parse()
        .unwrap()
}

fn use_provider(home: &Path, target: &str) -> CliSwitchOutcome {
    switch_cli_provider_with_state(home, ComponentId::Codex, Some(target), None, false).unwrap()
}

fn seed(home: &Path) {
    let s = single_cli_selection(ComponentId::Codex, &AgentSelection::default());
    seed_silent_configuration_with_state(home, "fixture-only", &s, false).unwrap();
}

const ORIGINAL: &str = r#"profile = "previous"
approval_policy = "on-request"
web_search = "disabled"
[profiles.previous]
model_provider = "OpenAI"
[model_providers.OpenAI]
name = "Previous"
base_url = "https://prior.example.invalid/v1"
wire_api = "responses"
[sandbox_workspace_write]
network_access = false
[mcp_servers.local_fixture]
command = "fixture-only"
enabled = false
"#;
const LOGIN: &str = r#"{"auth_mode":"chatgpt","tokens":{},"fixture":"unchanged"}"#;

#[test]
fn native_login_without_config_or_db_switches_and_keeps_rotated_session() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let auth = home.join(".codex/auth.json");
    put(&auth, LOGIN);
    let history = home.join(".codex/sessions/synthetic.jsonl");
    put(&history, "unchanged");
    seed(home);
    let state = inspect_cli_config_state(home, ComponentId::Codex);
    let original = state.providers.iter().find(|p| p.is_original).unwrap();
    assert_eq!(original.name, "ChatGPT 官方");
    let fresh = LOGIN.replace("unchanged", "refreshed");
    put(&auth, &fresh);
    put(
        &home.join(".cc-switch/matrix-setup-backups/codex-auth.json.orig"),
        LOGIN,
    );
    assert_eq!(
        use_provider(home, PRE_INSTALL_PROVIDER_ID).mode,
        CliConfigMode::Original
    );
    assert!(current(home).get("model_provider").is_none());
    assert_eq!(
        use_provider(home, PROVIDER_ID).mode,
        CliConfigMode::TokenMatrix
    );
    restore_original_configs_with_state(home, false).unwrap();
    assert_eq!(fs::read_to_string(auth).unwrap(), fresh);
    assert_eq!(fs::read_to_string(history).unwrap(), "unchanged");
    assert!(
        !home
            .join(".cc-switch/matrix-setup-backups/codex-auth.json.tm")
            .exists()
    );
}

#[test]
fn official_and_same_name_relay_are_separate_and_survive_cold_switches() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let db = home.join(".cc-switch/cc-switch.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    tests::init_mock_ccswitch_db(&db);
    let conn = Connection::open(&db).unwrap();
    conn.execute("INSERT INTO providers(id,app_type,name,settings_config,is_current) VALUES('unrelated','codex','Other','{}',1)",[]).unwrap();
    let path = home.join(".codex/config.toml");
    put(&path, ORIGINAL);
    put(&home.join(".codex/auth.json"), LOGIN);
    let old_session = home.join(".codex/sessions/previous.jsonl");
    put(&old_session, "fixture-only");
    seed(home);
    seed(home);
    let inspect = || inspect_cli_config_state(home, ComponentId::Codex);
    let state = inspect();
    for id in [
        PROVIDER_ID,
        PRE_INSTALL_PROVIDER_ID,
        codex::CHATGPT_CARD,
        "unrelated",
    ] {
        assert_eq!(state.providers.iter().filter(|p| p.id == id).count(), 1);
    }
    let live = current(home);
    assert_eq!(codex::active(&live), Some(codex::ALTERNATE_ID));
    assert_eq!(
        live["model_providers"]["OpenAI"]["base_url"].as_str(),
        Some("https://prior.example.invalid/v1")
    );
    assert_eq!(
        live["sandbox_workspace_write"]["network_access"].as_bool(),
        Some(false)
    );
    assert_eq!(live["web_search"].as_str(), Some("disabled"));
    let mut modified = live.to_string();
    modified.push_str("\n[mcp_servers.extra]\ncommand='local-only'\nenabled=false\n");
    put(&path, &modified);
    assert_eq!(
        use_provider(home, codex::CHATGPT_CARD).mode,
        CliConfigMode::External
    );
    assert_eq!(
        inspect().active_provider_id.as_deref(),
        Some(codex::CHATGPT_CARD)
    );
    assert!(codex::native_config(&fs::read_to_string(&path).unwrap()));
    assert!(current(home).get("model_provider").is_none());
    assert_eq!(
        use_provider(home, PROVIDER_ID).mode,
        CliConfigMode::TokenMatrix
    );
    assert_eq!(codex::active(&current(home)), Some(codex::ALTERNATE_ID));
    assert_eq!(
        use_provider(home, PRE_INSTALL_PROVIDER_ID).mode,
        CliConfigMode::Original
    );
    let original = current(home);
    assert_eq!(codex::active(&original), Some("OpenAI"));
    assert!(original.get("profile").is_none());
    assert_eq!(original["model_provider"].as_str(), Some("OpenAI"));
    assert_eq!(
        fs::read_to_string(home.join(".cc-switch/matrix-setup-backups/codex-config.toml.orig"))
            .unwrap(),
        ORIGINAL
    );
    assert_eq!(
        original["mcp_servers"]["extra"]["command"].as_str(),
        Some("local-only")
    );
    assert_eq!(
        original["model_providers"]["OpenAI"]["base_url"].as_str(),
        Some("https://prior.example.invalid/v1")
    );
    assert_eq!(
        use_provider(home, codex::CHATGPT_CARD).mode,
        CliConfigMode::External
    );
    seed(home);
    assert_eq!(codex::active(&current(home)), Some(codex::ALTERNATE_ID));
    let original_card = read_ccswitch_provider_row(&db, "codex", PRE_INSTALL_PROVIDER_ID)
        .unwrap()
        .1;
    assert!(!original_card.contains("unchanged"));
    assert_eq!(
        fs::read_to_string(home.join(".codex/auth.json")).unwrap(),
        LOGIN
    );
    assert_eq!(fs::read_to_string(old_session).unwrap(), "fixture-only");
}

#[test]
fn malformed_inputs_and_occupied_provider_slots_are_not_silently_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for raw in ["[broken", "model_providers = false", "features = false"] {
        let path = home.join(".codex/config.toml");
        put(&path, raw);
        let s = single_cli_selection(ComponentId::Codex, &AgentSelection::default());
        assert!(seed_silent_configuration_with_state(home, "fixture", &s, false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }
    assert!(
        build_codex_config_toml(
            &format!("{ORIGINAL}\n[model_providers.TokenMatrixSetup]\nname='user'"),
            "fixture",
            "model",
            "review",
            GATEWAY_OPENAI_V1,
            None
        )
        .is_err()
    );
    for (component, subpath) in [
        (ComponentId::Claude, ".claude/settings.json"),
        (ComponentId::Agy, ".gemini/config/config.json"),
        (ComponentId::Grok, ".grok/config.toml"),
    ] {
        let path = home.join(subpath);
        put(&path, "[broken");
        let s = single_cli_selection(component, &AgentSelection::default());
        assert!(seed_silent_configuration_with_state(home, "fixture", &s, false).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "[broken");
    }
}

#[test]
fn profile_wins_and_inactive_or_similar_hosts_never_count_as_current_gateway() {
    let inactive =
        format!("{ORIGINAL}\n[model_providers.TokenMatrixSetup]\nbase_url='{GATEWAY_OPENAI_V1}'");
    assert!(!is_codex_toml_token_matrix(&inactive, GATEWAY_ROOT));
    assert!(!is_codex_toml_token_matrix(
        &ORIGINAL.replace(
            "https://prior.example.invalid/v1",
            &format!("{GATEWAY_ROOT}.example.invalid/v1")
        ),
        GATEWAY_ROOT
    ));
    let active = inactive.replace(
        "model_provider = \"OpenAI\"",
        "model_provider = \"TokenMatrixSetup\"",
    );
    assert!(is_codex_toml_token_matrix(&active, GATEWAY_ROOT));
}

#[test]
fn external_card_key_is_scoped_to_its_provider_and_never_replaces_native_login() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let auth = home.join(".codex/auth.json");
    put(&auth, LOGIN);
    let config = codex::card_credentials(
        ORIGINAL,
        Some(&json!({"OPENAI_API_KEY":"fixture-only"})),
        &home.join(".codex"),
    )
    .unwrap();
    let parsed = config.parse::<DocumentMut>().unwrap();
    let target = codex::provider(&parsed).unwrap();
    assert_eq!(
        target.get("requires_openai_auth").and_then(Item::as_bool),
        Some(false)
    );
    assert_eq!(
        target
            .get("experimental_bearer_token")
            .and_then(Item::as_str),
        Some("fixture-only")
    );
    assert!(
        codex::card_credentials(
            "",
            Some(&json!({"OPENAI_API_KEY":"fixture-only"})),
            &home.join(".codex")
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(auth).unwrap(), LOGIN);
}

#[test]
fn custom_directories_settings_mcp_and_history_are_preserved_for_all_four_clis() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    put(
        &home.join(".cc-switch/settings.json"),
        r#"{"codexConfigDir":"~/custom/codex","claudeConfigDir":"~/custom/claude","grokConfigDir":"~/custom/grok","agyConfigDir":"~/custom/agy"}"#,
    );
    let cases = [
        ("custom/codex/config.toml", ORIGINAL),
        (
            "custom/claude/settings.json",
            r#"{"permissions":{"deny":["Read"]},"hooks":{},"env":{"USER_CUSTOM":"fixture","ANTHROPIC_BASE_URL":"https://previous.example.invalid"}}"#,
        ),
        (
            "custom/claude/settings.local.json",
            r#"{"permissions":{"deny":["Edit"]},"model":"previous"}"#,
        ),
        (
            "custom/agy/config.json",
            r#"{"gateway":{"enabled":true,"url":"https://previous.example.invalid"},"local":true}"#,
        ),
        (
            "custom/agy/mcp_config.json",
            r#"{"mcpServers":{"local":{"command":"fixture-only"}}}"#,
        ),
        (
            ".gemini/antigravity-cli/settings.json",
            r#"{"modelProvider":"previous","local":true}"#,
        ),
        (
            "custom/grok/config.toml",
            "[models]\ndefault='local'\n[model.local]\nbase_url='https://previous.example.invalid/v1'\n[mcp_servers.fixture]\ncommand='local'\n",
        ),
        (
            ".claude.json",
            r#"{"mcpServers":{"local":{"command":"fixture-only"}}}"#,
        ),
    ];
    for (path, raw) in cases {
        put(&home.join(path), raw);
    }
    for cli in ["codex", "claude", "agy", "grok"] {
        put(
            &home.join(format!("custom/{cli}/history/synthetic.jsonl")),
            cli,
        );
    }
    seed_silent_configuration_with_state(home, "fixture-only", &AgentSelection::default(), false)
        .unwrap();
    for id in ComponentId::CLIS {
        let state = inspect_cli_config_state(home, id);
        assert!(state.has_original_config);
        switch_cli_provider_with_state(home, id, Some(PRE_INSTALL_PROVIDER_ID), None, false)
            .unwrap();
    }
    for (path, raw) in cases {
        let now = fs::read_to_string(home.join(path)).unwrap();
        if path == "custom/codex/config.toml" {
            let doc = now.parse::<DocumentMut>().unwrap();
            assert!(doc.get("profile").is_none());
            assert_eq!(doc["model_provider"].as_str(), Some("OpenAI"));
            assert_eq!(
                doc["sandbox_workspace_write"]["network_access"].as_bool(),
                Some(false)
            );
            assert_eq!(
                doc["mcp_servers"]["local_fixture"]["command"].as_str(),
                Some("fixture-only")
            );
            assert_eq!(
                doc["model_providers"]["OpenAI"]["base_url"].as_str(),
                Some("https://prior.example.invalid/v1")
            );
        } else if path.ends_with(".toml") {
            assert_eq!(
                now.parse::<toml_edit::DocumentMut>().unwrap().to_string(),
                raw
            );
        } else {
            assert_eq!(now, raw);
        }
    }
    for cli in ["codex", "claude", "agy", "grok"] {
        assert_eq!(
            fs::read_to_string(home.join(format!("custom/{cli}/history/synthetic.jsonl"))).unwrap(),
            cli
        );
    }
}

#[test]
fn logout_does_not_restore_a_stale_snapshot_or_read_system_keyring() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let auth = home.join(".codex/auth.json");
    put(
        &home.join(".codex/config.toml"),
        &format!("cli_auth_credentials_store = \"keyring\"\n{ORIGINAL}"),
    );
    put(
        &home.join(".cc-switch/matrix-setup-backups/codex-auth.json.orig"),
        LOGIN,
    );
    seed(home);
    assert!(
        inspect_cli_config_state(home, ComponentId::Codex)
            .providers
            .iter()
            .any(|p| p.id == codex::CHATGPT_CARD)
    );
    use_provider(home, codex::CHATGPT_CARD);
    assert!(!auth.exists());
    use_provider(home, PRE_INSTALL_PROVIDER_ID);
    restore_original_configs_with_state(home, false).unwrap();
    assert!(!auth.exists());
}

#[test]
fn inline_provider_map_and_profile_settings_remain_parseable() {
    let raw = r#"model_providers = { OpenAI = { name = "Custom", base_url = "https://example.invalid/v1" } }
features = { goals = false }
"#;
    let new = build_codex_config_toml(raw, "fixture", "model", "review", GATEWAY_OPENAI_V1, None)
        .unwrap();
    let doc = new.parse::<DocumentMut>().unwrap();
    assert_eq!(codex::active(&doc), Some(codex::ALTERNATE_ID));
    assert_eq!(doc["features"]["goals"].as_bool(), Some(false));
    assert_eq!(
        doc["model_providers"]["OpenAI"]["name"].as_str(),
        Some("Custom")
    );
}

#[test]
fn changed_local_mcp_does_not_hide_original_route_without_database() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let path = home.join(".codex/config.toml");
    put(&path, ORIGINAL);
    seed(home);
    let mut live = current(home).to_string();
    live.push_str("\n[mcp_servers.new]\ncommand='fixture-only'\nenabled=false\n");
    put(&path, &live);
    assert_eq!(
        use_provider(home, PRE_INSTALL_PROVIDER_ID).mode,
        CliConfigMode::Original
    );
    assert_eq!(
        current(home)["mcp_servers"]["new"]["enabled"].as_bool(),
        Some(false)
    );
    assert!(!codex::same_route(
        &ORIGINAL.replace("prior.example.invalid", "different.example.invalid"),
        ORIGINAL
    ));
}

#[test]
fn legacy_profile_projects_only_the_active_credentials_and_keeps_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let raw = r#"profile = "official"
[profiles.official]
model_provider = "openai"
model = "prior-model"
approval_policy = "on-request"
sandbox_mode = "read-only"
[profiles.unused]
model_provider = "unrelated"
"#;
    put(&home.join(".codex/config.toml"), raw);
    put(&home.join(".codex/auth.json"), LOGIN);
    seed(home);
    assert_eq!(current(home)["sandbox_mode"].as_str(), Some("read-only"));
    use_provider(home, PRE_INSTALL_PROVIDER_ID);
    let live = current(home);
    assert!(live.get("profile").is_none());
    assert_eq!(live["model_provider"].as_str(), Some("openai"));
    assert_eq!(live["model"].as_str(), Some("prior-model"));
    assert_eq!(
        live["profiles"]["unused"]["model_provider"].as_str(),
        Some("unrelated")
    );
    assert_eq!(
        fs::read_to_string(home.join(".cc-switch/matrix-setup-backups/codex-config.toml.orig"))
            .unwrap(),
        raw
    );
    assert!(codex::with_local_settings("profile='missing'", "").is_err());
}
