pub mod bundle;
pub mod credential;
pub mod diagnostics;
pub mod doctor;
pub mod installer;

use bundle::{ComponentId, OfflineBundle};
use installer::{SetupCoordinator, SetupSnapshot};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;

#[tauri::command]
fn setup_snapshot(coord: State<'_, Arc<SetupCoordinator>>) -> SetupSnapshot {
    coord.snapshot()
}

#[tauri::command]
fn setup_connect_key(
    api_key: String,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    credential::save_api_key(&api_key)?;
    coord
        .log
        .record("API Key 已加密保存至系统凭据存储", Some(&api_key));
    Ok(coord.snapshot())
}

#[tauri::command]
fn setup_disconnect_key(coord: State<'_, Arc<SetupCoordinator>>) -> Result<SetupSnapshot, String> {
    credential::delete_api_key()?;
    coord.log.record("已从系统凭据存储移除当前密钥", None);
    Ok(coord.snapshot())
}

#[tauri::command]
async fn setup_start_install(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.run_full_install().await
}

#[tauri::command]
fn setup_open_app(
    app: String,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<(), String> {
    let id = match app.as_str() {
        "orca" => ComponentId::Orca,
        "ccswitch" => ComponentId::Ccswitch,
        _ => return Err("不支持启动该目标应用".into()),
    };
    coord.open_desktop_app(id)
}

fn try_ingest_deeplink_urls<I, S>(urls: I, coord: &SetupCoordinator)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for raw in urls {
        if let Ok(parsed) = reqwest::Url::parse(raw.as_ref()) {
            if parsed.scheme() == "tokenmatrix" && parsed.host_str() == Some("connect") {
                if let Some((_, key)) = parsed.query_pairs().find(|(k, _)| k == "key") {
                    if credential::save_api_key(&key).is_ok() {
                        coord
                            .log
                            .record("已通过 tokenmatrix:// 唤起链接自动导入密钥", Some(&key));
                    }
                }
            }
        }
    }
}

fn resolve_bundle_root(app: &tauri::AppHandle) -> PathBuf {
    if let Ok(res_dir) = app.path().resource_dir() {
        let candidate = res_dir.join("bundle");
        if candidate.join("bundle-manifest.json").is_file() {
            return candidate;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/bundle")
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_focus();
            }
            if let Some(coord) = app.try_state::<Arc<SetupCoordinator>>() {
                try_ingest_deeplink_urls(argv, &coord);
            }
        }));
    }

    builder
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_deep_link::init())
        .setup(|app| {
            let bundle_root = resolve_bundle_root(app.handle());
            let bundle = OfflineBundle::load(bundle_root)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e))?;
            let coordinator = Arc::new(SetupCoordinator::new(bundle));

            if let Ok(Some(urls)) = app.deep_link().get_current() {
                try_ingest_deeplink_urls(urls.iter().map(|u| u.as_str()), &coordinator);
            }
            let coord_for_events = Arc::clone(&coordinator);
            app.deep_link().on_open_url(move |event| {
                try_ingest_deeplink_urls(event.urls().iter().map(|u| u.as_str()), &coord_for_events);
            });

            app.manage(coordinator);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            setup_snapshot,
            setup_connect_key,
            setup_disconnect_key,
            setup_start_install,
            setup_open_app,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Token Matrix Setup");
}
