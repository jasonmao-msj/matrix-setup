pub mod auth;
pub mod bundle;
pub mod credential;
pub mod diagnostics;
pub mod doctor;
pub mod feedback;
pub mod installer;
pub mod models;
pub mod repair;
pub mod site_config;
pub mod state;
pub mod update;

use auth::{EmailLoginRequest, LoginErrorPayload};
use bundle::{ComponentId, OfflineBundle};
use diagnostics::Diagnostics;
use feedback::{FeedbackReceipt, FeedbackRequest};
use installer::ccswitch::CliConfigMode;
use installer::{SetupCoordinator, SetupSnapshot, StepStatus};
use repair::{
    AiRepairPhase, AiRepairRequest, AiRepairResult, RepairImageAttachment, RepairNoteRequest,
    RepairReplyRequest,
};
use serde::Serialize;
use site_config::InstallerRepairConfig;
use update::{ApplyUpdateOutcome, UpdateInfo};
use serde_json::json;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tauri::{Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;

#[tauri::command]
fn setup_snapshot(coord: State<'_, Arc<SetupCoordinator>>) -> SetupSnapshot {
    coord.snapshot()
}

#[tauri::command]
async fn setup_login_email(
    request: EmailLoginRequest,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, LoginErrorPayload> {
    coord.login_with_email(request).await
}

#[tauri::command]
fn setup_open_website(path: Option<String>) -> Result<(), String> {
    auth::open_website(path.as_deref())
}

#[tauri::command]
async fn setup_recheck_balance(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.recheck_balance().await
}

#[tauri::command]
async fn setup_connect_key(
    api_key: String,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.connect_and_plan_key(&api_key).await
}

#[tauri::command]
fn setup_disconnect_key(coord: State<'_, Arc<SetupCoordinator>>) -> Result<SetupSnapshot, String> {
    coord.disconnect_key()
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

#[tauri::command]
async fn setup_submit_feedback(
    request: FeedbackRequest,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<FeedbackReceipt, String> {
    coord.submit_feedback(request).await
}

#[tauri::command]
async fn setup_submit_login_feedback(
    login: EmailLoginRequest,
    request: FeedbackRequest,
) -> Result<FeedbackReceipt, LoginErrorPayload> {
    feedback::submit_login_feedback(
        &login,
        request,
        &auth::effective_website_root(),
        &feedback::effective_feedback_endpoint(),
    )
    .await
}

#[tauri::command]
fn setup_restore_configs(coord: State<'_, Arc<SetupCoordinator>>) -> Result<SetupSnapshot, String> {
    coord.restore_original_configs()
}

#[tauri::command]
async fn setup_get_repair_config(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<InstallerRepairConfig, String> {
    Ok(coord.get_repair_config().await)
}

#[tauri::command]
async fn setup_run_ai_repair(
    request: AiRepairRequest,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<AiRepairResult, String> {
    coord.run_ai_repair(request).await
}

#[tauri::command]
async fn setup_start_ai_repair(
    request: AiRepairRequest,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.start_ai_repair_session(request)
}

#[tauri::command]
fn setup_reply_ai_repair(
    request: RepairReplyRequest,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.reply_ai_repair(request)
}

#[tauri::command]
fn setup_note_ai_repair(
    request: RepairNoteRequest,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.note_ai_repair(request)
}

#[tauri::command]
fn setup_reorient_ai_repair(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.reorient_ai_repair()
}

#[tauri::command]
fn setup_cancel_ai_repair(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.cancel_ai_repair()
}

#[tauri::command]
async fn setup_check_update(
    force: Option<bool>,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<Option<UpdateInfo>, String> {
    Ok(coord.check_for_updates(force.unwrap_or(false)).await)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplyUpdateResponse {
    exiting: bool,
    message: Option<String>,
}

#[tauri::command]
fn setup_open_update_download(coord: State<'_, Arc<SetupCoordinator>>) -> Result<(), String> {
    coord.open_update_download()
}

#[tauri::command]
async fn setup_start_update_download(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.inner().start_update_download().await
}

#[tauri::command]
fn setup_cancel_update_download(coord: State<'_, Arc<SetupCoordinator>>) -> SetupSnapshot {
    coord.cancel_update_download()
}

#[tauri::command]
fn setup_apply_update_and_restart(
    app: tauri::AppHandle,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<ApplyUpdateResponse, String> {
    match coord.apply_update_and_restart()? {
        ApplyUpdateOutcome::ExitNow => {
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                app.exit(0);
            });
            Ok(ApplyUpdateResponse {
                exiting: true,
                message: None,
            })
        }
        ApplyUpdateOutcome::OpenedInstaller { message } => Ok(ApplyUpdateResponse {
            exiting: false,
            message: Some(message),
        }),
    }
}

#[tauri::command]
async fn setup_apply_deferred_reconcile(
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    coord.apply_deferred_reconcile().await
}

#[tauri::command]
fn setup_dismiss_post_upgrade_notice(coord: State<'_, Arc<SetupCoordinator>>) -> SetupSnapshot {
    coord.dismiss_post_upgrade_notice()
}

#[tauri::command]
async fn setup_switch_cli_config(
    component: String,
    provider_id: Option<String>,
    coord: State<'_, Arc<SetupCoordinator>>,
) -> Result<SetupSnapshot, String> {
    let id = ComponentId::from_wire_id(&component)
        .filter(|c| c.is_cli())
        .ok_or_else(|| "仅支持切换命令行工具的配置".to_string())?;
    coord.switch_cli_config(id, provider_id).await
}


fn try_ingest_deeplink_urls<I, S>(
    urls: I,
    coord: &Arc<SetupCoordinator>,
    app_handle: Option<&tauri::AppHandle>,
) where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut imported = false;
    let mut should_focus = false;
    for raw in urls {
        if let Ok(parsed) = reqwest::Url::parse(raw.as_ref()) {
            if parsed.scheme() == "tokenmatrix" {
                match parsed.host_str() {
                    Some("connect") => {
                        should_focus = true;
                        if let Some((_, key)) = parsed.query_pairs().find(|(k, _)| k == "key") {
                            if credential::save_api_key(&key).is_ok() {
                                credential::delete_account_email();
                                coord
                                    .log
                                    .record("已通过 tokenmatrix:// 唤起链接自动导入凭据", Some(&key));
                                imported = true;
                            }
                        }
                    }
                    Some("open") | Some("repair") | None => {
                        should_focus = true;
                    }
                    _ => {}
                }
            }
        }
    }
    if should_focus {
        if let Some(handle) = app_handle {
            if let Some(window) = handle.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }
    }
    if imported {
        let coord_bg = Arc::clone(coord);
        tauri::async_runtime::spawn(async move {
            coord_bg.refresh_stored_key_plan().await;
        });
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum AutorunAction {
    Install,
    ConnectOnly,
    InstallThenRestore,
    InstallThenSwitch(ComponentId),
    InstallThenSwitchRoundtrip {
        component: ComponentId,
        target_provider_id: Option<String>,
    },
    InstallThenRepair(String),
    Repair(String),
}

fn parse_cli_component_arg(raw: &str) -> Result<ComponentId, String> {
    ComponentId::from_wire_id(raw)
        .filter(|c| c.is_cli())
        .ok_or_else(|| format!("不支持的 CLI 组件参数: {}", raw.trim()))
}

fn parse_autorun_action(raw: &str) -> Result<AutorunAction, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("install") {
        return Ok(AutorunAction::Install);
    }
    if trimmed.eq_ignore_ascii_case("connect_only") {
        return Ok(AutorunAction::ConnectOnly);
    }
    if trimmed.eq_ignore_ascii_case("install_then_restore") {
        return Ok(AutorunAction::InstallThenRestore);
    }
    if let Some(rest) = trimmed.strip_prefix("install_then_switch_roundtrip:") {
        let (comp_part, target_provider_id) = match rest.split_once(':') {
            Some((c, pid)) => {
                let clean_pid = pid.trim();
                if clean_pid.is_empty() {
                    return Err(format!("无效的目标供应商参数: {trimmed}"));
                }
                (c, Some(clean_pid.to_owned()))
            }
            None => (rest, None),
        };
        return Ok(AutorunAction::InstallThenSwitchRoundtrip {
            component: parse_cli_component_arg(comp_part)?,
            target_provider_id,
        });
    }
    if let Some(rest) = trimmed.strip_prefix("install_then_switch:") {
        return Ok(AutorunAction::InstallThenSwitch(
            parse_cli_component_arg(rest)?,
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("install_then_repair:") {
        let comp = repair::normalize_repair_component(rest)?;
        return Ok(AutorunAction::InstallThenRepair(comp.to_owned()));
    }
    if let Some(rest) = trimmed.strip_prefix("repair:") {
        let comp = repair::normalize_repair_component(rest)?;
        return Ok(AutorunAction::Repair(comp.to_owned()));
    }
    Err(format!("不支持的 MATRIX_SETUP_AUTORUN_ACTION: {trimmed}"))
}

/// 面向一次性 CI 运行机端到端验收的自动执行通道：
/// 仅当显式传入 `MATRIX_SETUP_AUTORUN_RESULT` 结果文件路径时激活，
/// 从标准输入管道安全读取测试密钥，按 `MATRIX_SETUP_AUTORUN_ACTION`（默认 `install`）
/// 完整执行对应动作（安装、配置恢复、单项卸载或手动 AI 修复），
/// 并将脱敏验收回执原子写入结果文件后退出进程。
fn encode_base64_standard(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn load_autorun_repair_images() -> Result<Vec<RepairImageAttachment>, String> {
    let Some(raw) = std::env::var_os("MATRIX_SETUP_AUTORUN_REPAIR_IMAGES") else {
        return Ok(Vec::new());
    };
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut attachments = Vec::new();
    for path in std::env::split_paths(&raw) {
        if path.as_os_str().is_empty() {
            continue;
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("读取 E2E 修复截图 {} 失败: {e}", path.display()))?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mime_type = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            other => return Err(format!("不支持的 E2E 修复截图扩展名: .{other}")),
        }
        .to_owned();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("screenshot.png")
            .to_owned();
        attachments.push(RepairImageAttachment {
            name,
            mime_type,
            data_base64: encode_base64_standard(&bytes),
        });
    }
    Ok(attachments)
}

/// 通过生产前端一致的 `start_ai_repair_session` 异步交互式通道执行 AI 修复并等待终态。
async fn run_autorun_ai_repair_session(
    coord: &Arc<SetupCoordinator>,
    req: AiRepairRequest,
) -> Result<AiRepairResult, String> {
    coord.start_ai_repair_session(req)?;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let snap = coord.snapshot();
        let state = snap.ai_repair;
        if state.phase == AiRepairPhase::WaitingUser {
            if let Some(q) = state.pending_question {
                let chosen = q
                    .options
                    .iter()
                    .find(|o| o.recommended)
                    .or_else(|| q.options.first());
                let reply_req = RepairReplyRequest {
                    option_id: chosen.map(|o| o.id.clone()),
                    option_label: chosen.map(|o| o.label.clone()),
                    text: if chosen.is_none() {
                        "请自动按最稳妥方案修复并验证".into()
                    } else {
                        String::new()
                    },
                    images: Vec::new(),
                };
                let _ = coord.reply_ai_repair(reply_req);
                continue;
            }
        }
        if !state.running {
            return state
                .last_result
                .ok_or_else(|| "AI 修复会话已结束但未返回 lastResult".to_string());
        }
    }
}

fn spawn_autorun_if_requested(app_handle: tauri::AppHandle, coord: Arc<SetupCoordinator>) -> bool {
    let Some(result_path_os) = std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT") else {
        return false;
    };
    let result_path = PathBuf::from(result_path_os);
    if result_path.as_os_str().is_empty() {
        return false;
    }

    let read_from_stdin = std::env::var("MATRIX_SETUP_E2E_KEY_STDIN").as_deref() == Ok("1");
    let test_feedback = std::env::var("MATRIX_SETUP_AUTORUN_TEST_FEEDBACK").unwrap_or_default();
    let check_update =
        std::env::var("MATRIX_SETUP_AUTORUN_CHECK_UPDATE").as_deref() == Ok("1");
    let raw_action = std::env::var("MATRIX_SETUP_AUTORUN_ACTION").unwrap_or_default();
    let repair_issues: Vec<String> = std::env::var("MATRIX_SETUP_AUTORUN_REPAIR_ISSUE")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let repair_desc = std::env::var("MATRIX_SETUP_AUTORUN_REPAIR_DESC").unwrap_or_default();

    tauri::async_runtime::spawn(async move {
        let wall_start = Instant::now();
        let raw_key = if read_from_stdin {
            tokio::task::spawn_blocking(|| {
                let mut buf = String::new();
                let _ = std::io::stdin().take(4096).read_to_string(&mut buf);
                buf.trim().to_owned()
            })
            .await
            .unwrap_or_default()
        } else {
            String::new()
        };

        let mut error_msg: Option<String> = None;
        let mut feedback_id: Option<String> = None;
        let mut repair_result: Option<AiRepairResult> = None;
        let update_info: Option<UpdateInfo> = if check_update {
            coord.check_for_updates(true).await
        } else {
            None
        };
        let action_label = if raw_action.trim().is_empty() {
            "install".to_owned()
        } else {
            raw_action.trim().to_owned()
        };

        let parsed_action = parse_autorun_action(&raw_action);

        if raw_key.is_empty() {
            error_msg = Some("未从标准输入管道收到 E2E 测试密钥".into());
        } else if let Err(e) = &parsed_action {
            error_msg = Some(e.clone());
        } else if let Err(e) = coord.connect_and_plan_key(&raw_key).await {
            error_msg = Some(format!("connect_and_plan_key failed: {e}"));
        } else if let Ok(action) = parsed_action.as_ref() {
            match action {
                AutorunAction::Install => {
                    if let Err(e) = coord.run_full_install().await {
                        error_msg = Some(format!("run_full_install failed: {e}"));
                    }
                }
                AutorunAction::ConnectOnly => {}
                AutorunAction::InstallThenRestore => {
                    if let Err(e) = coord.run_full_install().await {
                        error_msg = Some(format!("run_full_install failed: {e}"));
                    } else if let Err(e) = coord.restore_original_configs() {
                        error_msg = Some(format!("restore_original_configs failed: {e}"));
                    }
                }
                AutorunAction::InstallThenSwitch(comp) => {
                    if let Err(e) = coord.run_full_install().await {
                        error_msg = Some(format!("run_full_install failed: {e}"));
                    } else if let Err(e) = coord.switch_cli_config(*comp, None).await {
                        error_msg = Some(format!("switch_cli_config failed: {e}"));
                    }
                }
                AutorunAction::InstallThenSwitchRoundtrip {
                    component: comp,
                    target_provider_id,
                } => {
                    if let Err(e) = coord.run_full_install().await {
                        error_msg = Some(format!("run_full_install failed: {e}"));
                    } else {
                        match coord
                            .switch_cli_config(*comp, target_provider_id.clone())
                            .await
                        {
                            Err(e) => {
                                error_msg = Some(format!("switch_cli_config to target failed: {e}"));
                            }
                            Ok(snap_switched) => {
                                let row_after_first =
                                    snap_switched.rows.iter().find(|r| r.id == *comp);
                                let first_ok = match target_provider_id.as_deref() {
                                    Some(pid) => row_after_first.is_some_and(|r| {
                                        let expected_mode = if pid == "pre-install-backup" {
                                            Some(CliConfigMode::Original)
                                        } else {
                                            Some(CliConfigMode::External)
                                        };
                                        r.active_provider_id.as_deref() == Some(pid)
                                            && r.config_mode == expected_mode
                                    }),
                                    None => row_after_first
                                        .is_some_and(|r| r.config_mode == Some(CliConfigMode::Original)),
                                };
                                if !first_ok {
                                    let got_mode = row_after_first.and_then(|r| r.config_mode);
                                    let got_pid = row_after_first
                                        .and_then(|r| r.active_provider_id.as_deref());
                                    error_msg = Some(format!(
                                        "首次切换后 {} 状态不匹配 (target={:?}, got_pid={:?}, got_mode={:?})",
                                        comp.title(),
                                        target_provider_id,
                                        got_pid,
                                        got_mode
                                    ));
                                } else {
                                    match coord
                                        .switch_cli_config(*comp, Some("token-matrix".into()))
                                        .await
                                    {
                                        Err(e) => {
                                            error_msg = Some(format!(
                                                "switch_cli_config back to tokenMatrix failed: {e}"
                                            ));
                                        }
                                        Ok(snap_tm) => {
                                            let tm_ok = snap_tm
                                                .rows
                                                .iter()
                                                .find(|r| r.id == *comp)
                                                .is_some_and(|r| {
                                                    r.config_mode == Some(CliConfigMode::TokenMatrix)
                                                });
                                            if !tm_ok {
                                                error_msg = Some(format!(
                                                    "二次切回后 {} configMode 未恢复为 tokenMatrix",
                                                    comp.title()
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                AutorunAction::InstallThenRepair(comp) => {
                    if let Err(e) = coord.run_full_install().await {
                        error_msg = Some(format!("run_full_install failed: {e}"));
                    } else {
                        match load_autorun_repair_images() {
                            Ok(images) => {
                                let req = AiRepairRequest {
                                    component: comp.clone(),
                                    issue_ids: repair_issues.clone(),
                                    custom_description: repair_desc.clone(),
                                    images,
                                };
                                match run_autorun_ai_repair_session(&coord, req).await {
                                    Ok(res) => repair_result = Some(res),
                                    Err(e) => {
                                        error_msg =
                                            Some(format!("start_ai_repair_session failed: {e}"))
                                    }
                                }
                            }
                            Err(e) => error_msg = Some(e),
                        }
                    }
                }
                AutorunAction::Repair(comp) => match load_autorun_repair_images() {
                    Ok(images) => {
                        let req = AiRepairRequest {
                            component: comp.clone(),
                            issue_ids: repair_issues.clone(),
                            custom_description: repair_desc.clone(),
                            images,
                        };
                        match run_autorun_ai_repair_session(&coord, req).await {
                            Ok(res) => repair_result = Some(res),
                            Err(e) => {
                                error_msg = Some(format!("start_ai_repair_session failed: {e}"))
                            }
                        }
                    }
                    Err(e) => error_msg = Some(e),
                },
            }
        }

        if matches!(test_feedback.as_str(), "1" | "login") && !raw_key.is_empty() {
            let mut request = FeedbackRequest {
                platform: Some("orca".into()),
                categories: vec!["其他".into()],
                description: "Automated E2E feedback smoke check".into(),
                images: Vec::new(),
                api_key_override: None,
            };
            let result = if test_feedback == "login" {
                // E04 必须使用登录页同一命令，仅向同一个本机模拟站发送合成身份。
                let site = auth::effective_website_root();
                if site.starts_with("http://127.0.0.1:") && site == models::effective_gateway_root() {
                    let login = EmailLoginRequest {
                        email: ["fixture", "example.invalid"].join("@"),
                        password: "mock-only".into(),
                        totp_code: None,
                    };
                    setup_submit_login_feedback(login, request).await.map_err(|e| e.code)
                } else {
                    Err("登录反馈自动验收仅支持本机模拟站".to_owned())
                }
            } else {
                request.api_key_override = Some(raw_key.clone());
                coord.submit_feedback(request).await
            };
            match result {
                Ok(receipt) => feedback_id = Some(receipt.id),
                Err(e) if error_msg.is_none() => {
                    error_msg = Some(format!("submit_feedback failed: {e}"));
                }
                Err(_) => {}
            }
        }

        let total_elapsed_ms = wall_start.elapsed().as_millis() as u64;
        let snap = coord.snapshot();
        let rows_all_ready = snap.rows.iter().any(|r| r.status == StepStatus::Ready)
            && snap
                .rows
                .iter()
                .all(|r| matches!(r.status, StepStatus::Ready | StepStatus::Skipped));
        let action_ok = match parsed_action.as_ref() {
            Ok(AutorunAction::Install) => error_msg.is_none() && rows_all_ready,
            Ok(AutorunAction::ConnectOnly) => error_msg.is_none() && snap.plan_ready,
            Ok(AutorunAction::InstallThenRestore)
            | Ok(AutorunAction::InstallThenSwitch(_))
            | Ok(AutorunAction::InstallThenSwitchRoundtrip { .. }) => {
                error_msg.is_none() && rows_all_ready
            }
            Ok(AutorunAction::InstallThenRepair(_)) | Ok(AutorunAction::Repair(_)) => {
                error_msg.is_none() && repair_result.as_ref().is_some_and(|r| r.ok)
            }
            Err(_) => false,
        };
        let all_ready = match parsed_action.as_ref() {
            Ok(AutorunAction::Install) => error_msg.is_none() && rows_all_ready,
            _ => action_ok,
        };

        let probe_count: usize = snap.rows.iter().map(|r| r.model_probes.len()).sum();
        let ai_tasks = coord.log.run_tasks_snapshot();

        let authorized_agents: Vec<&str> = snap
            .rows
            .iter()
            .filter(|r| r.kind == "cli" && r.status != StepStatus::Skipped)
            .map(|r| r.id.as_str())
            .collect();
        let skipped_agents: Vec<&str> = snap
            .rows
            .iter()
            .filter(|r| r.kind == "cli" && r.status == StepStatus::Skipped)
            .map(|r| r.id.as_str())
            .collect();

        let disk_log_path = coord
            .log
            .log_file_path()
            .map(|p| p.to_string_lossy().into_owned());

        let report = json!({
            "ready": all_ready,
            "action": action_label,
            "actionOk": action_ok,
            "stubBundle": snap.stub_bundle,
            "target": snap.target,
            "elapsedMs": total_elapsed_ms,
            "probeCount": probe_count,
            "authorizedAgents": authorized_agents,
            "skippedAgents": skipped_agents,
            "rows": snap.rows,
            "aiTasks": ai_tasks,
            "repairResult": repair_result,
            "updateInfo": update_info,
            "logFilePath": disk_log_path,
            "feedbackReceiptId": feedback_id,
            "error": error_msg.map(|e| Diagnostics::redact(&e, Some(&raw_key))),
        });

        if let Some(parent) = result_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp_path = result_path.with_extension("json.tmp");
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            if std::fs::write(&tmp_path, bytes).is_ok() {
                let _ = std::fs::rename(&tmp_path, &result_path);
            }
        }

        let _ = credential::delete_api_key();
        app_handle.exit(0);
    });

    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
            if let Some(coord) = app.try_state::<Arc<SetupCoordinator>>() {
                coord.cancel_deferred_exit_flag();
                try_ingest_deeplink_urls(argv, &coord, Some(app));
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

            let state_dir = app
                .path()
                .app_local_data_dir()
                .or_else(|_| app.path().app_data_dir())
                .ok();
            let diagnostics = match app.path().app_data_dir() {
                Ok(app_data) => Diagnostics::with_app_data(&app_data),
                Err(_) => Diagnostics::in_memory(),
            };
            let coordinator = Arc::new(SetupCoordinator::with_diagnostics_and_state_dir(
                bundle,
                diagnostics,
                state_dir,
            ));

            let autorun = spawn_autorun_if_requested(app.handle().clone(), Arc::clone(&coordinator));
            if !autorun {
                #[cfg(any(windows, target_os = "linux"))]
                {
                    let _ = app.deep_link().register_all();
                }

                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    try_ingest_deeplink_urls(
                        urls.iter().map(|u| u.as_str()),
                        &coordinator,
                        Some(app.handle()),
                    );
                }
                let coord_for_events = Arc::clone(&coordinator);
                let handle_for_events = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    try_ingest_deeplink_urls(
                        event.urls().iter().map(|u| u.as_str()),
                        &coord_for_events,
                        Some(&handle_for_events),
                    );
                });

                // 非 autorun 正常启动瞬间立即签收升级健康文件（macOS 10 秒防回滚握手）并读取升级交接信息
                let upgrade_handoff =
                    update::acknowledge_post_upgrade_startup(env!("CARGO_PKG_VERSION"));

                let coord_initial_plan = Arc::clone(&coordinator);
                tauri::async_runtime::spawn(async move {
                    coord_initial_plan.refresh_local_inspection().await;
                    coord_initial_plan.refresh_stored_key_plan().await;
                    coord_initial_plan
                        .handle_post_upgrade_startup(upgrade_handoff)
                        .await;
                    coord_initial_plan
                        .reconcile_pending_orca_wallet_plugin_on_startup()
                        .await;
                });

                let coord_update_check = Arc::clone(&coordinator);
                tauri::async_runtime::spawn(async move {
                    let _ = coord_update_check.check_for_updates(false).await;
                });
            }

            app.manage(coordinator);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if let Some(coord) = window.app_handle().try_state::<Arc<SetupCoordinator>>() {
                    if coord.should_defer_exit_for_orca_plugin() {
                        api.prevent_close();
                        let _ = window.hide();
                        let app_handle = window.app_handle().clone();
                        let coord_bg = Arc::clone(&coord);
                        tauri::async_runtime::spawn(async move {
                            coord_bg
                                .wait_orca_plugin_drain_or_timeout(std::time::Duration::from_secs(20))
                                .await;
                            let still_hidden = app_handle
                                .get_webview_window("main")
                                .and_then(|w| w.is_visible().ok())
                                .map(|vis| !vis)
                                .unwrap_or(true);
                            if still_hidden {
                                app_handle.exit(0);
                            } else {
                                coord_bg.cancel_deferred_exit_flag();
                            }
                        });
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            setup_snapshot,
            setup_login_email,
            setup_open_website,
            setup_recheck_balance,
            setup_connect_key,
            setup_disconnect_key,
            setup_start_install,
            setup_open_app,
            setup_submit_feedback,
            setup_submit_login_feedback,
            setup_restore_configs,
            setup_get_repair_config,
            setup_run_ai_repair,
            setup_start_ai_repair,
            setup_reply_ai_repair,
            setup_note_ai_repair,
            setup_reorient_ai_repair,
            setup_cancel_ai_repair,
            setup_check_update,
            setup_open_update_download,
            setup_start_update_download,
            setup_cancel_update_download,
            setup_apply_update_and_restart,
            setup_apply_deferred_reconcile,
            setup_dismiss_post_upgrade_notice,
            setup_switch_cli_config,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Token Matrix Setup");
}

#[cfg(test)]
mod acl_consistency_tests {
    use super::{parse_autorun_action, AutorunAction, ComponentId};
    use serde_json::Value;
    use std::collections::BTreeSet;

    fn extract_tauri_command_names(lib_rs: &str) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let lines: Vec<&str> = lib_rs.lines().collect();
        for i in 0..lines.len() {
            if lines[i].trim() == "#[tauri::command]" {
                for next in lines.iter().skip(i + 1) {
                    let trimmed = next.trim();
                    if let Some(after_fn) = trimmed
                        .strip_prefix("async fn ")
                        .or_else(|| trimmed.strip_prefix("fn "))
                    {
                        if let Some(name) = after_fn.split('(').next() {
                            names.insert(name.trim().to_owned());
                        }
                        break;
                    }
                }
            }
        }
        names
    }

    #[test]
    fn every_tauri_command_is_registered_in_build_rs_and_capabilities_acl() {
        let lib_rs = include_str!("lib.rs");
        let build_rs = include_str!("../build.rs");
        let cap_json = include_str!("../capabilities/default.json");

        let commands = extract_tauri_command_names(lib_rs);
        assert!(
            commands.contains("setup_login_email"),
            "未解析到 setup_login_email 命令"
        );
        assert!(
            commands.contains("setup_open_website"),
            "未解析到 setup_open_website 命令"
        );
        assert!(
            commands.contains("setup_recheck_balance"),
            "未解析到 setup_recheck_balance 命令"
        );
        assert!(
            !commands.contains("setup_set_install_orca"),
            "不应再存在 setup_set_install_orca 命令"
        );
        assert!(
            commands.contains("setup_get_repair_config"),
            "未解析到 setup_get_repair_config 命令"
        );
        assert!(
            commands.contains("setup_run_ai_repair"),
            "未解析到 setup_run_ai_repair 命令"
        );
        for interactive_cmd in [
            "setup_start_ai_repair",
            "setup_reply_ai_repair",
            "setup_note_ai_repair",
            "setup_reorient_ai_repair",
            "setup_cancel_ai_repair",
        ] {
            assert!(
                commands.contains(interactive_cmd),
                "未解析到 {interactive_cmd} 命令"
            );
        }
        assert!(
            commands.contains("setup_check_update"),
            "未解析到 setup_check_update 命令"
        );
        assert!(
            commands.contains("setup_open_update_download"),
            "未解析到 setup_open_update_download 命令"
        );
        for online_update_cmd in [
            "setup_start_update_download",
            "setup_cancel_update_download",
            "setup_apply_update_and_restart",
            "setup_apply_deferred_reconcile",
            "setup_dismiss_post_upgrade_notice",
        ] {
            assert!(
                commands.contains(online_update_cmd),
                "未解析到 {online_update_cmd} 命令"
            );
        }
        assert!(
            !commands.contains("setup_uninstall_cli"),
            "v0.5.0 统一官方标准 CLI 后不应再保留 setup_uninstall_cli 命令"
        );
        assert!(commands.len() >= 13, "命令数量异常: {commands:?}");



        let cap: Value = serde_json::from_str(cap_json).expect("解析 capabilities/default.json 失败");
        let perms: BTreeSet<String> = cap["permissions"]
            .as_array()
            .expect("capabilities.permissions 应为数组")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();

        for cmd in &commands {
            let quoted = format!("\"{cmd}\"");
            assert!(
                build_rs.contains(&quoted),
                "命令 {cmd} 缺少在 src-tauri/build.rs 的 AppManifest::commands 中的注册"
            );
            let expected_perm = format!("allow-{}", cmd.replace('_', "-"));
            assert!(
                perms.contains(&expected_perm),
                "命令 {cmd} 缺少在 src-tauri/capabilities/default.json 中的权限 {expected_perm}"
            );
        }
    }

    #[test]
    fn parses_autorun_actions_for_cloud_vm_e2e() {
        assert_eq!(parse_autorun_action("").unwrap(), AutorunAction::Install);
        assert_eq!(
            parse_autorun_action("install").unwrap(),
            AutorunAction::Install
        );
        assert_eq!(
            parse_autorun_action("connect_only").unwrap(),
            AutorunAction::ConnectOnly
        );
        assert_eq!(
            parse_autorun_action("install_then_restore").unwrap(),
            AutorunAction::InstallThenRestore
        );
        assert_eq!(
            parse_autorun_action("install_then_switch:codex").unwrap(),
            AutorunAction::InstallThenSwitch(ComponentId::Codex)
        );
        assert_eq!(
            parse_autorun_action("install_then_switch_roundtrip:codex").unwrap(),
            AutorunAction::InstallThenSwitchRoundtrip {
                component: ComponentId::Codex,
                target_provider_id: None,
            }
        );
        assert_eq!(
            parse_autorun_action("install_then_switch_roundtrip:agy:antigravity-official")
                .unwrap(),
            AutorunAction::InstallThenSwitchRoundtrip {
                component: ComponentId::Agy,
                target_provider_id: Some("antigravity-official".into()),
            }
        );
        assert_eq!(
            parse_autorun_action("install_then_switch_roundtrip:grok:xai-official").unwrap(),
            AutorunAction::InstallThenSwitchRoundtrip {
                component: ComponentId::Grok,
                target_provider_id: Some("xai-official".into()),
            }
        );
        assert_eq!(
            parse_autorun_action("repair:grok").unwrap(),
            AutorunAction::Repair("grok".into())
        );
        assert_eq!(
            parse_autorun_action("repair:claude").unwrap(),
            AutorunAction::Repair("claude".into())
        );
        assert_eq!(
            parse_autorun_action("install_then_repair:general").unwrap(),
            AutorunAction::InstallThenRepair("general".into())
        );
        assert!(parse_autorun_action("uninstall:codex").is_err());
        assert!(parse_autorun_action("unknown_action").is_err());
    }

    fn parse_ts_interface_fields(ts_source: &str, interface_name: &str) -> std::collections::BTreeSet<String> {
        let marker = format!("export interface {interface_name} {{");
        let start = ts_source
            .find(&marker)
            .unwrap_or_else(|| panic!("未在 src/setup.ts 找到 {marker}"));
        let after_open = &ts_source[start + marker.len()..];
        let mut depth = 1i32;
        let mut body_end = after_open.len();
        for (idx, ch) in after_open.char_indices() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    body_end = idx;
                    break;
                }
            }
        }
        let body = &after_open[..body_end];
        let mut fields = std::collections::BTreeSet::new();
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            if let Some((raw_name, _)) = trimmed.split_once(':') {
                let clean = raw_name.trim().trim_end_matches('?').trim();
                if !clean.is_empty() && clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    fields.insert(clean.to_owned());
                }
            }
        }
        fields
    }

    fn json_object_keys(val: &serde_json::Value) -> std::collections::BTreeSet<String> {
        val.as_object()
            .expect("expected JSON object")
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn frontend_typescript_contract_matches_rust_serialized_snapshot() {
        use super::*;
        use crate::bundle::BundleMode;
        use crate::installer::ccswitch::CliProviderOption;
        use crate::installer::{ComponentRow, OrcaWalletPluginUiStatus};
        use crate::repair::{
            AiRepairState, RepairPendingQuestion, RepairQuestionOption, RepairStep, RepairStepKind,
        };
        use crate::site_config::ModelProbeResult;
        use crate::update::{PostUpgradeNotice, ReconcileStatus, UpdateDownloadState, UpdatePhase};
        use std::collections::BTreeSet;

        let ts_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/setup.ts");
        let ts_src = std::fs::read_to_string(&ts_path)
            .unwrap_or_else(|e| panic!("读取 {} 失败: {e}", ts_path.display()));

        let sample_probe = ModelProbeResult {
            model: "gpt-6.3-astra".into(),
            tier: "flagship".into(),
            ok: true,
            elapsed_ms: 420,
            error: None,
        };
        let sample_provider = CliProviderOption {
            id: "token-matrix".into(),
            name: "Token Matrix".into(),
            is_current: true,
            is_token_matrix: true,
            is_original: false,
        };
        let sample_row = ComponentRow {
            id: ComponentId::Codex,
            title: "Codex CLI".into(),
            kind: "cli".into(),
            status: StepStatus::Ready,
            installed: true,
            installed_version: Some("0.177.4".into()),
            needs_upgrade: false,
            upgrade_reason: None,
            has_original_config: true,
            config_mode: Some(CliConfigMode::TokenMatrix),
            active_provider_id: Some("token-matrix".into()),
            active_provider_name: Some("Token Matrix".into()),
            providers: vec![sample_provider.clone()],
            version: Some("0.177.4".into()),
            selected_model: Some("gpt-6.3-astra".into()),
            progress_percent: Some(100),
            install_path: Some("~/.local/bin/codex".into()),
            detail: "已就绪".into(),
            model_probes: vec![sample_probe.clone()],
        };
        let sample_update = UpdateInfo {
            current_version: "0.5.8".into(),
            latest_version: "0.5.9".into(),
            has_update: true,
            published_at: Some("2026-12-16T00:00:00Z".into()),
            file_size: Some(10_485_760),
            install_note: Some("直接覆盖安装".into()),
            source: "website".into(),
            sha256: Some("a".repeat(64)),
        };
        let sample_update_state = UpdateDownloadState {
            phase: UpdatePhase::Downloading,
            target_version: Some("0.5.9".into()),
            downloaded_bytes: 5_242_880,
            total_bytes: Some(10_485_760),
            percent: Some(50),
            speed_bytes_per_sec: Some(1_048_576),
            source_label: Some("国内加速通道".into()),
            can_apply_in_place: true,
            in_place_block_reason: None,
            error: None,
        };
        let sample_post_upgrade = PostUpgradeNotice {
            from_version: "0.5.8".into(),
            to_version: "0.5.9".into(),
            title: "新功能待同步".into(),
            summary: "新功能待同步".into(),
            items: vec!["更新模型名称与客户端配置".into()],
            reconcile_status: ReconcileStatus::PendingConfirm,
            deferred_reason: None,
            pending_components: vec!["codex".into()],
        };
        let sample_apply_resp = ApplyUpdateResponse {
            exiting: true,
            message: None,
        };
        let sample_step = RepairStep {
            id: 1,
            kind: RepairStepKind::Write,
            text: "修改 ~/.claude/settings.json".into(),
            detail: Some("清理冲突键".into()),
            timestamp_ms: 1700000000000,
        };
        let sample_opt = RepairQuestionOption {
            id: "opt-1".into(),
            label: "推荐方案".into(),
            recommended: true,
            danger: false,
        };
        let sample_question = RepairPendingQuestion {
            id: "q-1".into(),
            question: "确认覆盖冲突配置？".into(),
            options: vec![sample_opt.clone()],
            allow_free_text: true,
        };
        let sample_repair_result = AiRepairResult {
            ok: true,
            component: "claude".into(),
            engine: Some("Codex CLI".into()),
            rounds: 1,
            elapsed_ms: 2100,
            summary: "修复完成".into(),
            error: None,
            touched_files: vec!["~/.claude/settings.json".into()],
        };
        let sample_repair_state = AiRepairState {
            running: false,
            phase: AiRepairPhase::Succeeded,
            component: Some("claude".into()),
            engine: Some("Codex CLI".into()),
            round: 1,
            max_rounds: 3,
            started_at: 1700000000000,
            elapsed_ms: 2100,
            message: "已完成".into(),
            steps: vec![sample_step.clone()],
            touched_files: vec!["~/.claude/settings.json".into()],
            pending_question: Some(sample_question.clone()),
            has_pending_note: false,
            last_result: Some(sample_repair_result.clone()),
        };
        let sample_snapshot = SetupSnapshot {
            app_version: "0.5.9".into(),
            update_info: Some(sample_update.clone()),
            update_state: sample_update_state.clone(),
            post_upgrade_notice: Some(sample_post_upgrade.clone()),
            connected: true,
            account_email: Some("demo@example.com".into()),
            account_nickname: Some("Demo".into()),
            masked_key: Some("sk-t****1234".into()),
            plan_ready: true,
            needs_recharge: false,
            recharge_notice: Some("当前模型钱包余额 ¥5.00，充值满 ¥10 后即可继续".into()),
            recharge_action_path: Some(crate::auth::WALLET_RECHARGE_PATH.into()),
            authorized_agent_count: 3,

            target: "windows-x64".into(),
            bundle_mode: BundleMode::Thin,
            install_orca: true,
            has_installed: true,
            orca_wallet_plugin_status: OrcaWalletPluginUiStatus::Pending,
            ai_repair: sample_repair_state.clone(),
            install_dir: Some("~/.local/bin".into()),
            stub_bundle: false,
            running: false,
            has_failure: false,
            log_file_path: Some("~/setup.log".into()),
            started_at: 1700000000000,
            elapsed_ms: 35000,
            rows: vec![sample_row.clone()],
            events: vec!["ok".into()],
        };

        let pairs: Vec<(&str, BTreeSet<String>)> = vec![
            ("SetupSnapshot", json_object_keys(&serde_json::to_value(&sample_snapshot).unwrap())),
            ("ComponentRow", json_object_keys(&serde_json::to_value(&sample_row).unwrap())),
            ("CliProviderOption", json_object_keys(&serde_json::to_value(&sample_provider).unwrap())),
            ("ModelProbeResult", json_object_keys(&serde_json::to_value(&sample_probe).unwrap())),
            ("UpdateInfo", json_object_keys(&serde_json::to_value(&sample_update).unwrap())),
            ("UpdateDownloadState", json_object_keys(&serde_json::to_value(&sample_update_state).unwrap())),
            ("PostUpgradeNotice", json_object_keys(&serde_json::to_value(&sample_post_upgrade).unwrap())),
            ("ApplyUpdateResponse", json_object_keys(&serde_json::to_value(&sample_apply_resp).unwrap())),
            ("AiRepairState", json_object_keys(&serde_json::to_value(&sample_repair_state).unwrap())),
            ("AiRepairResult", json_object_keys(&serde_json::to_value(&sample_repair_result).unwrap())),
            ("RepairStep", json_object_keys(&serde_json::to_value(&sample_step).unwrap())),
            ("RepairPendingQuestion", json_object_keys(&serde_json::to_value(&sample_question).unwrap())),
            ("RepairQuestionOption", json_object_keys(&serde_json::to_value(&sample_opt).unwrap())),
        ];

        for (iface, rust_keys) in pairs {
            let ts_keys = parse_ts_interface_fields(&ts_src, iface);
            assert_eq!(
                rust_keys, ts_keys,
                "Rust 序列化结构与前端 src/setup.ts interface {iface} 字段集合不一致（请同步更新前后端类型与 Playwright Mock）"
            );
        }
    }
}

