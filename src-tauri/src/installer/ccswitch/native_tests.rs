use super::*;

const CLIENTS: [(ComponentId, &str); 3] = [
    (
        ComponentId::Claude,
        ".claude/projects/old-project/turn.jsonl",
    ),
    (
        ComponentId::Agy,
        ".gemini/antigravity-cli/conversations/turn.db",
    ),
    (
        ComponentId::Grok,
        ".grok/sessions/old-project/turn/chat_history.jsonl",
    ),
];

fn histories(home: &Path) {
    for (_, path) in CLIENTS {
        let file = home.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "untouched").unwrap();
    }
}

fn seed(home: &Path) {
    let selection = AgentSelection {
        codex_model: None,
        claude_gateway_discovery_enabled: true,
        claude_tiers: ClaudeTierModels {
            sonnet: Some("fixture".into()),
            ..Default::default()
        },
        ..AgentSelection::default()
    };
    seed_silent_configuration_with_state(home, "fixture-account", &selection, false).unwrap();
}

fn set_preference(entry: &Native, preference: &str) {
    if entry.id == ComponentId::Grok {
        let mut live = read_optional_config(&entry.live)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        live["mcp_servers"]["personal"]["command"] = value(preference);
        live["model"]["private"]["base_url"] = value("https://custom.example.invalid");
        fs::write(&entry.live, live.to_string()).unwrap();
    } else {
        let mut live = read_json_object(&entry.live).unwrap();
        if entry.id == ComponentId::Claude {
            live["permissions"]["deny"] = json!([preference]);
            live["env"]["MY_LOCAL_PREFERENCE"] = json!("on");
        } else {
            live["plugins"]["personal"] = json!(preference);
        }
        fs::create_dir_all(entry.live.parent().unwrap()).unwrap();
        fs::write(&entry.live, live.to_string()).unwrap();
    }
}

fn verify_official(entry: &Native, preference: &str) {
    let raw = read_optional_config(&entry.live).unwrap();
    assert!(!raw.contains("fixture-account"));
    assert!(!raw.contains(GATEWAY_ROOT));
    assert!(raw.contains(preference));
    match entry.id {
        ComponentId::Claude => {
            let live = read_json_object(&entry.live).unwrap();
            assert_eq!(live["env"], json!({"MY_LOCAL_PREFERENCE":"on"}));
            assert_eq!(live["permissions"]["deny"], json!([preference]));
        }
        ComponentId::Agy => assert!(
            read_json_object(&entry.live)
                .unwrap()
                .get("gateway")
                .is_none()
        ),
        ComponentId::Grok => {
            let doc = raw.parse::<DocumentMut>().unwrap();
            assert_eq!(
                doc["model"]["private"]["base_url"].as_str(),
                Some("https://custom.example.invalid")
            );
            assert!(doc.get("models").is_none());
        }
        _ => unreachable!(),
    }
}

#[test]
fn native_sessions_switch_both_ways_without_backups_and_keep_later_settings() {
    for with_db in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        histories(home);
        let dir = home.join(".cc-switch");
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cc-switch.db");
        if with_db {
            tests::init_mock_ccswitch_db(&db);
            Connection::open(&db)
                .unwrap()
                .execute("DELETE FROM providers", [])
                .unwrap();
        }
        let dirs = resolve_ccswitch_config_dir_overrides(home);
        seed(home);
        seed(home);
        for (id, transcript) in CLIENTS {
            let entry = Native::for_client(&dirs, id).unwrap();
            let state = inspect_cli_config_state(home, id);
            assert!(state.has_original_config);
            assert_eq!(
                state
                    .providers
                    .iter()
                    .filter(|p| p.name == entry.name && p.is_original)
                    .count(),
                1
            );
            assert!(
                !dir.join("matrix-setup-backups")
                    .join(format!("{}.orig", entry.label))
                    .exists()
            );
            set_preference(&entry, "after-install");
            assert_eq!(
                switch_cli_config_with_state(home, id, None, false).unwrap(),
                CliConfigMode::Original
            );
            verify_official(&entry, "after-install");
            set_preference(&entry, "after-switch");
            let managed =
                switch_cli_provider_with_state(home, id, Some(PROVIDER_ID), None, false).unwrap();
            assert_eq!(managed.mode, CliConfigMode::TokenMatrix);
            let raw = read_optional_config(&entry.live).unwrap();
            assert!(raw.contains("after-switch") && raw.contains("fixture-account"));
            let original = switch_cli_provider_with_state(
                home,
                id,
                Some(PRE_INSTALL_PROVIDER_ID),
                None,
                false,
            )
            .unwrap();
            assert_eq!(original.mode, CliConfigMode::Original);
            assert_eq!(original.provider_name, entry.name);
            verify_official(&entry, "after-switch");
            assert_eq!(
                fs::read_to_string(home.join(transcript)).unwrap(),
                "untouched"
            );
            if with_db {
                let app = app_type_for_cli(id).unwrap();
                let (_, card) =
                    read_ccswitch_provider_row(&db, app, PRE_INSTALL_PROVIDER_ID).unwrap();
                assert_eq!(card, "{}");
                let active = read_ccswitch_providers_for_app(home, app, GATEWAY_ROOT);
                assert_eq!(
                    active
                        .iter()
                        .filter(|p| p.is_current && p.is_original)
                        .count(),
                    1
                );
            }
        }
    }
}

#[test]
fn fresh_install_does_not_invent_an_original_account_after_first_chat() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    seed(home);
    histories(home);
    seed(home);
    for (id, _) in CLIENTS {
        let state = inspect_cli_config_state(home, id);
        assert!(!state.has_original_config);
        assert!(switch_cli_config_with_state(home, id, None, false).is_err());
    }
    restore_original_configs_with_state(home, false).unwrap();
    for (id, _) in CLIENTS {
        assert!(!inspect_cli_config_state(home, id).has_original_config);
    }
    seed(home);
    for (id, _) in CLIENTS {
        assert!(!inspect_cli_config_state(home, id).has_original_config);
    }
}

#[test]
fn native_restore_all_keeps_preferences_and_does_not_touch_unrecognized_hosts() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    histories(home);
    let dirs = resolve_ccswitch_config_dir_overrides(home);
    let agy = Native::for_client(&dirs, ComponentId::Agy).unwrap();
    set_preference(&agy, "old-plugin");
    seed(home);
    for (id, _) in CLIENTS {
        set_preference(&Native::for_client(&dirs, id).unwrap(), "new-plugin");
    }
    restore_original_configs_with_state(home, false).unwrap();
    for (id, transcript) in CLIENTS {
        let entry = Native::for_client(&dirs, id).unwrap();
        verify_official(&entry, "new-plugin");
        assert_eq!(
            fs::read_to_string(home.join(transcript)).unwrap(),
            "untouched"
        );
    }
    let unknown = json!({"gateway":{"url":format!("{GATEWAY_ROOT}.example.invalid"),"apiKey":"external-only"}}).to_string();
    fs::write(&agy.live, &unknown).unwrap();
    assert!(!agy.remove_managed(GATEWAY_ROOT).unwrap());
    assert_eq!(fs::read_to_string(agy.live).unwrap(), unknown);
}

#[test]
fn damaged_grok_snapshots_never_replace_the_current_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    histories(home);
    seed(home);
    let backup = home.join(".cc-switch/matrix-setup-backups");
    let dirs = resolve_ccswitch_config_dir_overrides(home);
    let grok = Native::for_client(&dirs, ComponentId::Grok).unwrap();
    switch_cli_config_with_state(home, ComponentId::Grok, None, false).unwrap();
    set_preference(&grok, "do-not-lose");
    let before = fs::read(&grok.live).unwrap();
    for raw in [
        "[broken".into(),
        "[models]\ndefault='missing'".into(),
        format!("[models]\ndefault='bad'\n[model.bad]\nbase_url='{GATEWAY_OPENAI_V1}'\n"),
    ] {
        fs::write(grok.snapshot(&backup), raw).unwrap();
        assert!(
            switch_cli_provider_with_state(home, ComponentId::Grok, Some(PROVIDER_ID), None, false)
                .is_err()
        );
        assert_eq!(fs::read(&grok.live).unwrap(), before);
    }
}

#[test]
fn cold_account_must_match_snapshot_or_card_and_source_directory() {
    for db in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        histories(home);
        let cc = home.join(".cc-switch");
        fs::create_dir_all(&cc).unwrap();
        if db {
            tests::init_mock_ccswitch_db(&cc.join("cc-switch.db"));
        }
        let dirs = resolve_ccswitch_config_dir_overrides(home);
        seed(home);
        for (id, _) in CLIENTS {
            let entry = Native::for_client(&dirs, id).unwrap();
            switch_for_account(
                home,
                id,
                Some(PRE_INSTALL_PROVIDER_ID),
                None,
                false,
                Some("other-account"),
            )
            .unwrap();
            let before = read_optional_config(&entry.live).unwrap();
            for wrong in ["", "another-account"] {
                assert!(
                    switch_for_account(home, id, Some(PROVIDER_ID), None, false, Some(wrong))
                        .is_err()
                );
                assert_eq!(read_optional_config(&entry.live).unwrap(), before);
            }
            switch_for_account(
                home,
                id,
                Some(PROVIDER_ID),
                None,
                false,
                Some("fixture-account"),
            )
            .unwrap();
        }
    }
}

#[test]
fn unrelated_credentials_and_invalid_snapshots_do_not_replace_preferences() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    histories(home);
    let dirs = resolve_ccswitch_config_dir_overrides(home);
    let backup = home.join(".cc-switch/matrix-setup-backups");
    seed(home);
    for id in [ComponentId::Claude, ComponentId::Agy] {
        let entry = Native::for_client(&dirs, id).unwrap();
        let good = fs::read(&entry.live).unwrap();
        if id == ComponentId::Claude {
            let mut mixed = read_json_object(&entry.live).unwrap();
            mixed["env"]["ANTHROPIC_API_KEY"] = json!("foreign-fixture");
            fs::write(&entry.live, mixed.to_string()).unwrap();
            assert!(
                switch_cli_provider_with_state(
                    home,
                    id,
                    Some(PRE_INSTALL_PROVIDER_ID),
                    None,
                    false
                )
                .is_err()
            );
            assert_eq!(read_json_object(&entry.live).unwrap(), mixed);
            fs::write(&entry.live, &good).unwrap();
        }
        switch_cli_config_with_state(home, id, None, false).unwrap();
        set_preference(&entry, "personal");
        let original = fs::read(&entry.live).unwrap();
        let mut broken: Value = serde_json::from_slice(&good).unwrap();
        let field = if id == ComponentId::Claude {
            "/env/ANTHROPIC_AUTH_TOKEN"
        } else {
            "/gateway/apiKey"
        };
        for secret in [Value::Null, json!(""), json!(PROXY_PLACEHOLDER)] {
            *broken.pointer_mut(field).unwrap() = secret;
            fs::write(entry.snapshot(&backup), broken.to_string()).unwrap();
            assert!(
                switch_cli_provider_with_state(home, id, Some(PROVIDER_ID), None, false).is_err()
            );
            assert_eq!(fs::read(&entry.live).unwrap(), original);
        }
        fs::write(entry.snapshot(&backup), &good).unwrap();
        let extra = if id == ComponentId::Claude {
            dirs.claude_dir.join("settings.local.json")
        } else {
            home.join(".gemini/antigravity-cli/settings.json")
        };
        fs::write(
            &extra,
            if id == ComponentId::Claude {
                r#"{"apiKeyHelper":"custom"}"#
            } else {
                r#"{"modelProvider":"other"}"#
            },
        )
        .unwrap();
        assert!(switch_cli_provider_with_state(home, id, Some(PROVIDER_ID), None, false).is_err());
        assert_eq!(fs::read(&entry.live).unwrap(), original);
    }
}

#[test]
fn custom_directory_marker_and_snapshot_do_not_cross_profiles() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    seed(home);
    let cc = home.join(".cc-switch/settings.json");
    fs::write(
        &cc,
        "\u{feff}{\"claudeConfigDir\":\"~/old\",\"preference\":true}",
    )
    .unwrap();
    fs::create_dir_all(home.join("old/projects/has-history")).unwrap();
    seed(home);
    let id = ComponentId::Claude;
    assert!(inspect_cli_config_state(home, id).has_original_config);
    switch_cli_config_with_state(home, id, None, false).unwrap();
    let saved = read_json_object(&cc).unwrap();
    assert_eq!(saved["claudeConfigDir"], "~/old");
    assert_eq!(saved["preference"], true);
    fs::write(&cc, r#"{"claudeConfigDir":"~/different"}"#).unwrap();
    fs::create_dir_all(home.join("different/projects/has-history")).unwrap();
    assert!(switch_cli_provider_with_state(home, id, Some(PROVIDER_ID), None, false).is_err());
    assert!(!home.join("different/settings.json").exists());
    fs::write(&cc, "[broken").unwrap();
    assert!(
        seed_silent_configuration_with_state(
            home,
            "fixture-account",
            &AgentSelection::default(),
            false
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(&cc).unwrap(), "[broken");
}

#[test]
fn original_claude_local_only_and_grok_auxiliary_roles_are_not_native() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    histories(home);
    let local = home.join(".claude/settings.local.json");
    let prior = r#"{"env":{"ANTHROPIC_BASE_URL":"https://prior.example.invalid","ANTHROPIC_AUTH_TOKEN":"fixture-only"}}"#;
    fs::write(&local, prior).unwrap();
    let grok = home.join(".grok/config.toml");
    let roles = "[models]\nsession_summary='spare'\n[model.spare]\nbase_url='https://prior.example.invalid'\n";
    fs::write(&grok, roles).unwrap();
    seed(home);
    for id in [ComponentId::Claude, ComponentId::Grok] {
        assert!(
            inspect_cli_config_state(home, id)
                .providers
                .iter()
                .any(|p| p.is_original && p.name == PRE_INSTALL_PROVIDER_NAME)
        );
        assert_eq!(
            switch_cli_config_with_state(home, id, None, false).unwrap(),
            CliConfigMode::Original
        );
    }
    assert_eq!(fs::read_to_string(local).unwrap(), prior);
    assert!(!home.join(".claude/settings.json").exists());
    assert_eq!(fs::read_to_string(grok).unwrap(), roles);
}

#[test]
fn explicit_third_party_hides_unavailable_official_card_until_managed_is_selected() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    histories(home);
    let dir = home.join(".cc-switch");
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("cc-switch.db");
    tests::init_mock_ccswitch_db(&db);
    let row = json!({"env":{"ANTHROPIC_BASE_URL":"https://other.example.invalid","ANTHROPIC_AUTH_TOKEN":"fixture-other"}});
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE providers SET settings_config=?1 WHERE id='legacy-provider'",
            params![row.to_string()],
        )
        .unwrap();
    seed(home);
    let id = ComponentId::Claude;
    for target in [PRE_INSTALL_PROVIDER_ID, PROVIDER_ID, "legacy-provider"] {
        switch_cli_provider_with_state(home, id, Some(target), None, false).unwrap();
    }
    assert!(
        !inspect_cli_config_state(home, id)
            .providers
            .iter()
            .any(|p| p.is_original)
    );
    assert!(
        switch_cli_provider_with_state(home, id, Some(PRE_INSTALL_PROVIDER_ID), None, false)
            .is_err()
    );
    assert_eq!(
        read_json_object(&home.join(".claude/settings.json")).unwrap()["env"],
        row["env"]
    );
    switch_cli_provider_with_state(home, id, Some(PROVIDER_ID), None, false).unwrap();
    switch_cli_provider_with_state(home, id, Some(PRE_INSTALL_PROVIDER_ID), None, false).unwrap();
}
