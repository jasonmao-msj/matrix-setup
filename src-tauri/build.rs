fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/32x32.png");
    println!("cargo:rerun-if-changed=resources/bundle");
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            "setup_snapshot",
            "setup_login_email",
            "setup_open_website",
            "setup_recheck_balance",
            "setup_connect_key",

            "setup_disconnect_key",
            "setup_start_install",
            "setup_open_app",
            "setup_submit_feedback",
            "setup_submit_login_feedback",
            "setup_restore_configs",
            "setup_get_repair_config",
            "setup_run_ai_repair",
            "setup_start_ai_repair",
            "setup_reply_ai_repair",
            "setup_note_ai_repair",
            "setup_reorient_ai_repair",
            "setup_cancel_ai_repair",
            "setup_check_update",
            "setup_open_update_download",
            "setup_start_update_download",
            "setup_cancel_update_download",
            "setup_apply_update_and_restart",
            "setup_apply_deferred_reconcile",
            "setup_dismiss_post_upgrade_notice",
            "setup_switch_cli_config",
        ])),


    )
    .expect("failed to build tauri application permissions");
}
