pub mod ccswitch;
pub mod cli;
pub mod desktop;
pub mod env;
pub mod fs_ops;
pub mod orca_plugin;
pub mod preflight;
pub mod proc_exec;
pub mod tm_media;
pub mod verify;

use crate::auth::{self, EmailLoginRequest, LoginErrorPayload};
use crate::bundle::downloader::DownloadProgress;
use crate::bundle::{BundleMode, BundledArtifact, ComponentId, OfflineBundle};
use crate::credential;
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::doctor::{self, ComponentProgressBrief, FaultContext, MAX_REPAIR_ROUNDS};
use crate::feedback::{self, FeedbackReceipt, FeedbackRequest, FeedbackStage};
use crate::models::{self, AgentModelPlan, ModelPlan, ProbeModelSpec};
use crate::repair::{
    self, AiRepairPhase, AiRepairRequest, AiRepairResult, AiRepairState, RepairNoteRequest,
    RepairReplyRequest, RepairStep, RepairStepKind, RepairUserNote,
};
use crate::site_config::{
    self, InstallGateReport, InstallReportAiTask, InstallReportComponent, InstallReportDevice,
    InstallReportPayload, InstallerRepairConfig, InstallerSiteConfig, ModelProbeResult,
    WalletPluginReport, WalletPluginStatusUpdatePayload,
};
use crate::state::{self, ManagedLifecycle, SetupStateFile, CURRENT_CONFIG_REVISION};
use preflight::LegacyMigrationReport;
use crate::update::{
    self, ApplyUpdateOutcome, PostUpgradeNotice, ReconcileStatus, StagedUpdateArtifact,
    UpdateCheckResult, UpdateDownloadState, UpdateHandoff, UpdateInfo, UpdatePhase,
};
use desktop::{DesktopInspection, DetectedDesktopApp};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 实际安装流水线与界面展示顺序：先 4 个编程助手 CLI，再配置工具 CC Switch，最后桌面工作台 Orca。
const PIPELINE_ORDER: [ComponentId; 6] = [
    ComponentId::Codex,
    ComponentId::Claude,
    ComponentId::Agy,
    ComponentId::Grok,
    ComponentId::Ccswitch,
    ComponentId::Orca,
];

enum PreloadedCli {
    Skipped,
    AlreadyInstalled(PathBuf),
    Downloaded(PathBuf),
    Failed,
}

enum PreloadedDesktop {
    Skipped,
    AlreadySatisfied(DetectedDesktopApp),
    Downloaded {
        src: PathBuf,
        upgrading: bool,
        meta: BundledArtifact,
    },
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    Downloading,
    Installing,
    Healing,
    Verifying,
    Ready,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentRow {
    pub id: ComponentId,
    pub title: &'static str,
    pub kind: &'static str,
    pub status: StepStatus,
    pub installed: bool,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub needs_upgrade: bool,
    #[serde(default)]
    pub upgrade_reason: Option<String>,
    pub has_original_config: bool,
    pub config_mode: Option<ccswitch::CliConfigMode>,
    pub active_provider_id: Option<String>,
    pub active_provider_name: Option<String>,
    #[serde(default)]
    pub providers: Vec<ccswitch::CliProviderOption>,
    pub version: Option<String>,
    pub selected_model: Option<String>,
    pub progress_percent: Option<u8>,
    pub install_path: Option<String>,
    pub detail: String,
    #[serde(default)]
    pub model_probes: Vec<ModelProbeResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OrcaWalletPluginUiStatus {
    /// 无需展示引导（未装 Orca、已早已激活或未登录）
    #[default]
    None,
    /// 插件文件与只读交接凭据已预置，待用户打开 Orca 时自动同步开启钱包
    Pending,
    /// 已检测到 Orca 启动，正在后台完成钱包插件注册与只读凭据交接
    Activating,
    /// 本次刚刚完成同步开启（前端短暂提示“钱包已就绪”后淡出）
    Ready,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupSnapshot {
    pub app_version: String,
    pub update_info: Option<UpdateInfo>,
    pub update_state: UpdateDownloadState,
    pub post_upgrade_notice: Option<PostUpgradeNotice>,
    pub connected: bool,
    pub account_email: Option<String>,
    pub account_nickname: Option<String>,
    pub masked_key: Option<String>,
    pub plan_ready: bool,
    pub needs_recharge: bool,
    pub recharge_notice: Option<String>,
    pub recharge_action_path: Option<String>,
    pub authorized_agent_count: usize,
    pub target: String,
    pub bundle_mode: BundleMode,
    pub install_orca: bool,
    pub has_installed: bool,
    pub orca_wallet_plugin_status: OrcaWalletPluginUiStatus,
    pub ai_repair: AiRepairState,
    pub install_dir: Option<String>,
    pub stub_bundle: bool,
    pub running: bool,
    pub has_failure: bool,
    pub log_file_path: Option<String>,
    pub started_at: u64,
    pub elapsed_ms: u64,
    pub rows: Vec<ComponentRow>,
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct ComponentTelemetry {
    install_action: Option<String>,
    install_method: Option<String>,
    resolved_path: Option<String>,
    elapsed_ms: Option<u64>,
    gates: Vec<InstallGateReport>,
}

struct InnerState {
    running: bool,
    needs_recharge: bool,
    recharge_notice: Option<String>,
    recharge_action_path: Option<String>,
    started_at: u64,
    finished_at: u64,
    active_plan: Option<ModelPlan>,
    active_probe_nonce: Option<String>,
    site_config: Option<InstallerSiteConfig>,
    ai_repair: AiRepairState,
    update_cache: Option<UpdateCheckResult>,
    update_state: UpdateDownloadState,
    staged_update: Option<StagedUpdateArtifact>,
    update_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    post_upgrade_notice: Option<PostUpgradeNotice>,
    rows: BTreeMap<ComponentId, ComponentRow>,
    installed_paths: BTreeMap<ComponentId, PathBuf>,
    telemetry: BTreeMap<ComponentId, ComponentTelemetry>,
    legacy_migration: Option<LegacyMigrationReport>,
    orca_wallet_plugin_status: OrcaWalletPluginUiStatus,
    last_wallet_plugin_report: Option<WalletPluginReport>,
    current_run_report_key: Option<String>,
}

struct ActiveRepairSession {
    control_tx: tokio::sync::watch::Sender<doctor::RepairControlState>,
    reply_tx: Option<tokio::sync::oneshot::Sender<doctor::UserReplyPayload>>,
    pending_notes: Vec<RepairUserNote>,
    attachments_dir: PathBuf,
    attachment_seq: u32,
}

/// 懒开启 + 自动续期的安装探针免扣窗口状态：
/// 在真正调用模型网关前（首次自动 AI 自愈或 Stage 3 模型探针）才触发 `/probe/start`，
/// 避免下载数百 MB 安装包耗尽 TTL；长耗时排查期间每隔 5 分钟自动调用 `/probe/extend` 续期。
struct ProbeWindowGuardState {
    site_root: String,
    api_key: String,
    models: Vec<String>,
    attempted_start: bool,
    session: Option<site_config::ProbeWindowSession>,
    last_renewed_at: Option<std::time::Instant>,
}

const PROBE_WINDOW_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
/// 阶段 0B 大体积组件并发下载上限：最多同时下载 2 个组件（每组件 4 路 Range），
/// 避免 4 个百兆大包同时抢带宽导致单流饥饿与远端清单超时。
const MAX_CONCURRENT_COMPONENT_DOWNLOADS: usize = 2;

#[derive(Debug, Clone)]
struct ResolvedCliBinary {
    binary_path: PathBuf,
    version: Option<String>,
    install_method: &'static str,
}

pub struct SetupCoordinator {
    pub bundle: OfflineBundle,
    pub log: Diagnostics,
    app_data_dir: Option<PathBuf>,
    gate: Arc<tokio::sync::Mutex<()>>,
    update_gate: tokio::sync::Mutex<()>,
    download_semaphore: Arc<tokio::sync::Semaphore>,
    auto_doctor_gate: Arc<tokio::sync::Mutex<()>>,
    probe_window_mgr: tokio::sync::Mutex<Option<ProbeWindowGuardState>>,
    orca_plugin_watch_active: Arc<std::sync::atomic::AtomicBool>,
    orca_plugin_launch_tx: tokio::sync::watch::Sender<u64>,
    orca_plugin_activating_now: Arc<std::sync::atomic::AtomicBool>,
    orca_plugin_finish_notify: Arc<tokio::sync::Notify>,
    closing_deferred_exit: Arc<std::sync::atomic::AtomicBool>,
    state: Arc<Mutex<InnerState>>,
    repair_session: Arc<Mutex<Option<ActiveRepairSession>>>,
}

impl SetupCoordinator {
    pub fn new(bundle: OfflineBundle) -> Self {
        Self::with_diagnostics(bundle, Diagnostics::default())
    }

    pub fn with_diagnostics(bundle: OfflineBundle, log: Diagnostics) -> Self {
        Self::with_diagnostics_and_state_dir(bundle, log, None)
    }

    pub fn with_diagnostics_and_state_dir(
        bundle: OfflineBundle,
        log: Diagnostics,
        app_data_dir: Option<PathBuf>,
    ) -> Self {
        let (rows, installed_paths) = Self::initial_rows_and_paths(&bundle);
        let initial_wallet_status = if !bundle.manifest.stub {
            let state_dir = app_data_dir
                .clone()
                .or_else(|| dirs::data_local_dir().map(|d| d.join("com.tokenmatrix.setup")));
            let pending = state_dir
                .as_deref()
                .and_then(state::load_state)
                .is_some_and(|st| {
                    st.managed_lifecycle == ManagedLifecycle::Active && st.pending_orca_wallet_plugin
                });
            if pending {
                OrcaWalletPluginUiStatus::Pending
            } else {
                OrcaWalletPluginUiStatus::None
            }
        } else {
            OrcaWalletPluginUiStatus::None
        };
        let (orca_plugin_launch_tx, _) = tokio::sync::watch::channel(0u64);
        Self {
            bundle,
            log,
            app_data_dir,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            update_gate: tokio::sync::Mutex::new(()),
            download_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_COMPONENT_DOWNLOADS,
            )),
            auto_doctor_gate: Arc::new(tokio::sync::Mutex::new(())),
            probe_window_mgr: tokio::sync::Mutex::new(None),
            orca_plugin_watch_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            orca_plugin_launch_tx,
            orca_plugin_activating_now: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            orca_plugin_finish_notify: Arc::new(tokio::sync::Notify::new()),
            closing_deferred_exit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            state: Arc::new(Mutex::new(InnerState {
                running: false,
                needs_recharge: false,
                recharge_notice: None,
                recharge_action_path: None,
                started_at: 0,
                finished_at: 0,
                active_plan: None,
                active_probe_nonce: None,
                site_config: None,
                ai_repair: AiRepairState::default(),
                update_cache: None,
                update_state: UpdateDownloadState::default(),
                staged_update: None,
                update_cancel_tx: None,
                post_upgrade_notice: None,
                rows,
                installed_paths,
                telemetry: BTreeMap::new(),
                legacy_migration: None,
                orca_wallet_plugin_status: initial_wallet_status,
                last_wallet_plugin_report: None,
                current_run_report_key: None,
            })),
            repair_session: Arc::new(Mutex::new(None)),
        }
    }

    fn push_repair_step(
        repair_state: &mut AiRepairState,
        kind: RepairStepKind,
        text: String,
        detail: Option<String>,
    ) {
        let next_id = repair_state.steps.last().map(|s| s.id + 1).unwrap_or(1);
        repair_state.steps.push(RepairStep {
            id: next_id,
            kind,
            text,
            detail,
            timestamp_ms: now_ms(),
        });
        if repair_state.steps.len() > doctor::MAX_REPAIR_STEPS {
            let excess = repair_state.steps.len() - doctor::MAX_REPAIR_STEPS;
            repair_state.steps.drain(..excess);
        }
    }

    fn merge_repair_touched_files(repair_state: &mut AiRepairState, files: Vec<String>) {
        for f in files {
            if !f.is_empty() && !repair_state.touched_files.iter().any(|x| x == &f) {
                repair_state.touched_files.push(f);
            }
        }
    }

    fn set_component_telemetry(
        &self,
        id: ComponentId,
        action: Option<&str>,
        method: Option<&str>,
        resolved_path: Option<String>,
        elapsed_ms: Option<u64>,
    ) {
        let mut guard = self.state.lock().unwrap();
        let entry = guard.telemetry.entry(id).or_default();
        if let Some(a) = action {
            entry.install_action = Some(a.to_owned());
        }
        if let Some(m) = method {
            entry.install_method = Some(m.to_owned());
        }
        if let Some(p) = resolved_path {
            entry.resolved_path = Some(Diagnostics::redact(&p, None));
        }
        if let Some(ms) = elapsed_ms {
            entry.elapsed_ms = Some(ms);
        }
    }

    fn record_component_gate(&self, id: ComponentId, gate: InstallGateReport) {
        let mut guard = self.state.lock().unwrap();
        let entry = guard.telemetry.entry(id).or_default();
        if let Some(existing) = entry.gates.iter_mut().find(|g| g.gate == gate.gate) {
            *existing = gate;
        } else {
            entry.gates.push(gate);
        }
    }

    fn initial_rows_and_paths(
        bundle: &OfflineBundle,
    ) -> (BTreeMap<ComponentId, ComponentRow>, BTreeMap<ComponentId, PathBuf>) {
        let mut rows = BTreeMap::new();
        let mut installed_paths = BTreeMap::new();
        let bin_dir = if bundle.manifest.stub {
            None
        } else {
            preflight::managed_bin_dir().ok()
        };
        let home_dir = if bundle.manifest.stub {
            None
        } else {
            dirs::home_dir()
        };
        for id in ComponentId::ALL {
            let bundled_meta = bundle.manifest.components.get(&id);
            let mut version = bundled_meta.map(|c| c.version.clone());
            let mut installed = false;
            let mut installed_version: Option<String> = None;
            let mut needs_upgrade = false;
            let mut upgrade_reason: Option<String> = None;
            let mut install_path = None;
            let mut has_original_config = false;
            let mut config_mode = None;
            let mut active_provider_id = None;
            let mut active_provider_name = None;
            let mut providers = Vec::new();
            let detail: String;

            if id.is_cli() {
                if let Some(found) = bin_dir
                    .as_deref()
                    .and_then(|dir| cli::detect_managed_cli(id, dir))
                {
                    installed = true;
                    install_path = Some(display_install_location(id, &found));
                    installed_paths.insert(id, found);
                }
                if let Some(home) = home_dir.as_deref() {
                    let cfg_state = ccswitch::inspect_cli_config_state(home, id);
                    has_original_config = cfg_state.has_original_config;
                    config_mode = Some(cfg_state.mode);
                    active_provider_id = cfg_state.active_provider_id;
                    active_provider_name = cfg_state.active_provider_name;
                    providers = cfg_state.providers;
                }
                detail = if installed {
                    "已安装".into()
                } else {
                    "连接密钥后自动配置".into()
                };
            } else if !bundle.manifest.stub {
                if let Some(meta) = bundled_meta {
                    let floor = meta.minimum_version.as_str();
                    match desktop::inspect_installed_desktop(id, floor) {
                        DesktopInspection::Satisfied(app) => {
                            let ver = app.raw_version.unwrap_or_else(|| meta.version.clone());
                            installed = true;
                            installed_version = Some(ver.clone());
                            version = Some(ver.clone());
                            install_path = Some(display_install_location(id, &app.executable));
                            installed_paths.insert(id, app.executable);
                            detail = format!("本机已安装 v{ver}");
                        }
                        DesktopInspection::NeedsUpgrade { app, reason, .. } => {
                            needs_upgrade = true;
                            installed_version = app.raw_version.clone();
                            upgrade_reason = Some(reason);
                            install_path = Some(display_install_location(id, &app.executable));
                            detail = match app.raw_version.as_deref() {
                                Some(cur) if !cur.trim().is_empty() => {
                                    format!("当前 v{cur}，需升级至 v{}", meta.version)
                                }
                                _ => format!("旧版需升级至 v{}", meta.version),
                            };
                        }
                        DesktopInspection::Missing => {
                            detail = "待安装".into();
                        }
                    }
                } else {
                    detail = "准备就绪".into();
                }
            } else {
                detail = "准备就绪".into();
            }

            rows.insert(
                id,
                ComponentRow {
                    id,
                    title: id.title(),
                    kind: if id.is_cli() { "cli" } else { "desktop" },
                    status: StepStatus::Pending,
                    installed,
                    installed_version,
                    needs_upgrade,
                    upgrade_reason,
                    has_original_config,
                    config_mode,
                    active_provider_id,
                    active_provider_name,
                    providers,
                    version,
                    selected_model: None,
                    progress_percent: None,
                    install_path,
                    detail,
                    model_probes: Vec::new(),
                },
            );
        }
        (rows, installed_paths)
    }

    pub fn snapshot(&self) -> SetupSnapshot {
        let key_opt = credential::load_api_key().ok().flatten();
        let masked_key = key_opt.as_ref().map(|k| credential::mask_key(k));
        let account_email = if key_opt.is_some() {
            credential::load_account_email()
        } else {
            None
        };
        let account_nickname = if key_opt.is_some() {
            credential::load_account_nickname()
        } else {
            None
        };
        let guard = self.state.lock().unwrap();
        let now = now_ms();
        let elapsed_ms = if guard.started_at == 0 {
            0
        } else if guard.running {
            now.saturating_sub(guard.started_at)
        } else {
            guard.finished_at.saturating_sub(guard.started_at)
        };
        let (plan_ready, authorized_agent_count) = match &guard.active_plan {
            Some(p) => (true, p.authorized_agents().len()),
            None => (false, 0),
        };
        let bin_dir = preflight::managed_bin_dir().ok();
        let home_dir = if self.bundle.manifest.stub {
            None
        } else {
            dirs::home_dir()
        };
        let rows_vec: Vec<ComponentRow> = PIPELINE_ORDER
            .iter()
            .filter_map(|id| {
                let mut row = guard.rows.get(id).cloned()?;
                if id.is_cli() {
                    if self.bundle.manifest.stub {
                        row.installed = guard.installed_paths.contains_key(id)
                            || row.status == StepStatus::Ready;
                    } else {
                        let managed_hit = bin_dir
                            .as_deref()
                            .and_then(|dir| cli::detect_managed_cli(*id, dir));
                        let tracked_hit = guard
                            .installed_paths
                            .get(id)
                            .filter(|p| p.is_file())
                            .cloned();
                        if row.status == StepStatus::Ready {
                            row.installed = true;
                            row.needs_upgrade = false;
                        } else if row.needs_upgrade {
                            // 经版本/完整性复检判定为需升级：绝不在轮询时覆盖成已安装
                            row.installed = false;
                        } else if let Some(found) = managed_hit.or(tracked_hit) {
                            row.installed = true;
                            if row.install_path.is_none() {
                                row.install_path = Some(display_install_location(*id, &found));
                            }
                        } else {
                            row.installed = false;
                        }
                        if let Some(home) = home_dir.as_deref() {
                            let cfg_state = ccswitch::inspect_cli_config_state(home, *id);
                            row.has_original_config = cfg_state.has_original_config;
                            row.config_mode = Some(cfg_state.mode);
                            row.active_provider_id = cfg_state.active_provider_id;
                            row.active_provider_name = cfg_state.active_provider_name;
                            row.providers = cfg_state.providers;
                        }
                    }
                } else {
                    row.installed = row.installed
                        || guard.installed_paths.contains_key(id)
                        || row.status == StepStatus::Ready;
                }
                Some(row)
            })
            .collect();
        let has_failure = rows_vec.iter().any(|r| r.status == StepStatus::Failed)
            || self
                .log
                .last_task()
                .is_some_and(|t| t.outcome != "healed");
        let log_file_path = self
            .log
            .log_file_path()
            .map(|p| Diagnostics::redact(&p.display().to_string(), None));
        let install_dir = bin_dir.as_ref().map(|p| p.display().to_string());
        let has_installed = (guard.started_at > 0 && !guard.running)
            || rows_vec.iter().any(|r| r.kind == "cli" && r.installed);
        let mut ai_repair = guard.ai_repair.clone();
        if ai_repair.started_at > 0 && ai_repair.phase.is_active() {
            ai_repair.elapsed_ms = now_ms().saturating_sub(ai_repair.started_at);
        }
        SetupSnapshot {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            update_info: guard.update_cache.as_ref().map(|u| u.info.clone()),
            update_state: guard.update_state.clone(),
            post_upgrade_notice: guard.post_upgrade_notice.clone(),
            connected: masked_key.is_some(),
            account_email,
            account_nickname,
            masked_key,
            plan_ready,
            needs_recharge: guard.needs_recharge,
            recharge_notice: guard.recharge_notice.clone(),
            recharge_action_path: guard.recharge_action_path.clone(),
            authorized_agent_count,
            target: self.bundle.manifest.target.clone(),
            bundle_mode: self.bundle.manifest.mode,
            install_orca: true,
            has_installed,
            orca_wallet_plugin_status: if key_opt.is_some() {
                guard.orca_wallet_plugin_status
            } else {
                OrcaWalletPluginUiStatus::None
            },
            ai_repair,
            install_dir,
            stub_bundle: self.bundle.manifest.stub,
            running: guard.running,
            has_failure,
            log_file_path,
            started_at: guard.started_at,
            elapsed_ms,
            rows: rows_vec,
            events: self.log.snapshot(),
        }
    }

    /// 检查安装器是否存在更新版本（支持启动自动静默检查与手动复检，同周期并发请求自动合并去重）。
    pub async fn check_for_updates(&self, force: bool) -> Option<UpdateInfo> {
        if !force {
            let guard = self.state.lock().unwrap();
            if let Some(cached) = &guard.update_cache {
                return Some(cached.info.clone());
            }
        }

        let _lock = self.update_gate.lock().await;
        if !force {
            let guard = self.state.lock().unwrap();
            if let Some(cached) = &guard.update_cache {
                return Some(cached.info.clone());
            }
        }

        let current = env!("CARGO_PKG_VERSION");
        match update::check_latest_version(current, &self.bundle.manifest.target).await {
            Ok(result) => {
                let info = result.info.clone();
                {
                    let mut guard = self.state.lock().unwrap();
                    guard.update_cache = Some(result);
                }
                if info.has_update {
                    self.log.record(
                        format!(
                            "[版本检查] 发现新版安装器 v{}（当前 v{}），推荐下载新版重新安装以修复旧版本问题",
                            info.latest_version, info.current_version
                        ),
                        None,
                    );
                } else {
                    self.log.write_stage(
                        "INFO",
                        "update.check",
                        format!(
                            "当前安装器已是最新版本 v{}（远端 v{}，来源={}）",
                            info.current_version, info.latest_version, info.source
                        ),
                        None,
                    );
                }
                Some(info)
            }
            Err(err) => {
                self.log.write_stage(
                    "INFO",
                    "update.check",
                    format!("版本检查未完成（不影响正常使用）: {err}"),
                    None,
                );
                None
            }
        }
    }

    /// 使用系统默认浏览器打开已校验可信的新版安装包下载链接（降级兜底）。
    pub fn open_update_download(&self) -> Result<(), String> {
        let cached_url = {
            let guard = self.state.lock().unwrap();
            guard.update_cache.as_ref().map(|u| u.download_url.clone())
        };
        update::open_update_download(cached_url.as_deref(), &self.bundle.manifest.target)?;
        self.log
            .record("[版本升级] 已在默认浏览器打开新版安装器下载", None);
        Ok(())
    }

    /// 在后台独立任务启动新版安装器静默下载与验签，完全不占用 `self.gate`、不阻塞当前安装或界面操作。
    pub async fn start_update_download(self: &Arc<Self>) -> Result<SetupSnapshot, String> {
        // 若尚未检查过更新，先静默拉取最新清单
        let check_opt = {
            let guard = self.state.lock().unwrap();
            guard.update_cache.clone()
        };
        let check = match check_opt {
            Some(c) if c.info.has_update => c,
            _ => {
                let _ = self.check_for_updates(true).await;
                let guard = self.state.lock().unwrap();
                match guard.update_cache.clone() {
                    Some(c) if c.info.has_update => c,
                    _ => return Err("当前已是最新版本，无需在线升级".into()),
                }
            }
        };

        let target_ver = check.info.latest_version.clone();
        let cap = update::inspect_in_place_capability();
        let cancel_rx = {
            let mut guard = self.state.lock().unwrap();
            if guard.update_state.phase.is_busy()
                || (guard.update_state.phase == UpdatePhase::ReadyToRestart
                    && guard
                        .staged_update
                        .as_ref()
                        .is_some_and(|s| s.version == target_ver && s.installer_path.is_file()))
            {
                None
            } else {
                let (tx, rx) = tokio::sync::watch::channel(false);
                guard.update_cancel_tx = Some(tx);
                guard.staged_update = None;
                guard.update_state = UpdateDownloadState {
                    phase: UpdatePhase::Downloading,
                    target_version: Some(target_ver.clone()),
                    downloaded_bytes: 0,
                    total_bytes: check.info.file_size,
                    percent: Some(0),
                    speed_bytes_per_sec: None,
                    source_label: None,
                    can_apply_in_place: cap.can_apply,
                    in_place_block_reason: cap.reason.clone(),
                    error: None,
                };
                Some(rx)
            }
        };
        let Some(cancel_rx) = cancel_rx else {
            return Ok(self.snapshot());
        };

        self.log.record(
            format!("[在线升级] 开始后台静默下载新版本 v{target_ver}"),
            None,
        );

        let coord = Arc::clone(self);
        let target = self.bundle.manifest.target.clone();
        tauri::async_runtime::spawn(async move {
            let coord_prog = Arc::clone(&coord);
            let on_progress = Arc::new(move |prog: update::UpdateDownloadProgress| {
                let mut guard = coord_prog.state.lock().unwrap();
                if guard.update_state.phase != UpdatePhase::Downloading {
                    return;
                }
                guard.update_state.downloaded_bytes = prog.downloaded_bytes;
                guard.update_state.total_bytes = prog.total_bytes;
                guard.update_state.percent = prog.total_bytes.filter(|&t| t > 0).map(|tot| {
                    ((prog.downloaded_bytes.saturating_mul(100)) / tot).min(100) as u8
                });
                guard.update_state.speed_bytes_per_sec = if prog.speed_bytes_per_sec > 0 {
                    Some(prog.speed_bytes_per_sec)
                } else {
                    None
                };
                guard.update_state.source_label = Some(prog.source_label);
            });

            let coord_verify = Arc::clone(&coord);
            let on_verifying = move || {
                let mut guard = coord_verify.state.lock().unwrap();
                if guard.update_state.phase == UpdatePhase::Downloading {
                    guard.update_state.phase = UpdatePhase::Verifying;
                    guard.update_state.percent = Some(100);
                    guard.update_state.speed_bytes_per_sec = None;
                }
            };

            match update::download_and_verify_update(
                &check,
                &target,
                None,
                None,
                cancel_rx.clone(),
                on_progress,
                on_verifying,
            )
            .await
            {
                Ok(staged) => {
                    let can_in_place = staged.can_apply_in_place;
                    let block_reason = staged.in_place_block_reason.clone();
                    let ver = staged.version.clone();
                    {
                        let mut guard = coord.state.lock().unwrap();
                        guard.update_cancel_tx = None;
                        guard.staged_update = Some(staged);
                        guard.update_state.phase = UpdatePhase::ReadyToRestart;
                        guard.update_state.target_version = Some(ver.clone());
                        guard.update_state.percent = Some(100);
                        guard.update_state.speed_bytes_per_sec = None;
                        guard.update_state.can_apply_in_place = can_in_place;
                        guard.update_state.in_place_block_reason = block_reason;
                        guard.update_state.error = None;
                    }
                    coord.log.record(
                        format!("[在线升级] v{ver} 已后台下载并校验通过，等待用户点击立即重启升级"),
                        None,
                    );
                }
                Err(err) => {
                    let cancelled = *cancel_rx.borrow();
                    {
                        let mut guard = coord.state.lock().unwrap();
                        guard.update_cancel_tx = None;
                        guard.staged_update = None;
                        if cancelled {
                            guard.update_state = UpdateDownloadState::default();
                        } else {
                            guard.update_state.phase = UpdatePhase::Failed;
                            guard.update_state.speed_bytes_per_sec = None;
                            guard.update_state.error = Some(err.clone());
                        }
                    }
                    if cancelled {
                        coord
                            .log
                            .record("[在线升级] 用户已取消后台升级下载", None);
                    } else {
                        coord
                            .log
                            .record(format!("[在线升级] 后台下载/校验未完成: {err}"), None);
                    }
                }
            }
        });

        Ok(self.snapshot())
    }

    /// 取消正在进行的后台在线升级下载。
    pub fn cancel_update_download(&self) -> SetupSnapshot {
        {
            let mut guard = self.state.lock().unwrap();
            if let Some(tx) = guard.update_cancel_tx.take() {
                let _ = tx.send(true);
            }
            if guard.update_state.phase == UpdatePhase::Downloading
                || guard.update_state.phase == UpdatePhase::Failed
            {
                guard.update_state = UpdateDownloadState::default();
            }
        }
        self.snapshot()
    }

    /// 用户点击「立即重启升级」后，校验无正在进行的安装/AI 修复，再原子交接给新版更新器。
    pub fn apply_update_and_restart(&self) -> Result<ApplyUpdateOutcome, String> {
        let staged = {
            let mut guard = self.state.lock().unwrap();
            if guard.running {
                return Err("当前正在执行安装流水线，请等待安装完成后再点击重启升级".into());
            }
            if guard.ai_repair.phase.is_active() {
                return Err("当前正在执行 AI 修复，请等待修复完成后再点击重启升级".into());
            }
            let Some(staged) = guard.staged_update.clone() else {
                return Err("尚未下载好可用的新版安装包，请先点击在线升级".into());
            };
            guard.update_state.phase = UpdatePhase::Applying;
            guard.update_state.error = None;
            staged
        };

        let current = env!("CARGO_PKG_VERSION");
        match update::apply_staged_update_and_prepare_restart(&staged, current, &self.bundle) {
            Ok(outcome) => {
                if matches!(outcome, ApplyUpdateOutcome::OpenedInstaller { .. }) {
                    let mut guard = self.state.lock().unwrap();
                    guard.update_state.phase = UpdatePhase::ReadyToRestart;
                }
                self.log.record(
                    format!(
                        "[在线升级] 已移交至新版 v{}（模式={}）",
                        staged.version,
                        if matches!(outcome, ApplyUpdateOutcome::ExitNow) {
                            "原地静默切换重启"
                        } else {
                            "打开本地已校验安装包"
                        }
                    ),
                    None,
                );
                Ok(outcome)
            }
            Err(err) => {
                {
                    let mut guard = self.state.lock().unwrap();
                    guard.update_state.phase = UpdatePhase::Failed;
                    guard.update_state.error = Some(err.clone());
                }
                self.log
                    .record(format!("[在线升级] 触发重启升级失败: {err}"), None);
                Err(err)
            }
        }
    }

    fn effective_state_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.app_data_dir {
            return Some(dir.clone());
        }
        dirs::data_local_dir().map(|d| d.join("com.tokenmatrix.setup"))
    }

    fn record_lifecycle_state(
        &self,
        lifecycle: ManagedLifecycle,
        config_revision: Option<u32>,
        authorized_agents: Option<Vec<ComponentId>>,
        key_fingerprint: Option<String>,
        pending_reconcile: bool,
    ) {
        if cfg!(test) && self.app_data_dir.is_none() {
            return;
        }
        let Some(state_dir) = self.effective_state_dir() else {
            return;
        };
        let mut st = state::load_state(&state_dir).unwrap_or_default();
        st.managed_lifecycle = lifecycle;
        st.last_app_version = Some(env!("CARGO_PKG_VERSION").to_owned());
        if let Some(rev) = config_revision {
            st.applied_config_revision = rev;
        }
        if let Some(agents) = authorized_agents {
            st.last_authorized_agents = agents;
        }
        if let Some(fp) = key_fingerprint {
            st.key_fingerprint = Some(fp);
        }
        st.pending_reconcile = pending_reconcile;
        let _ = state::save_state(&state_dir, &st);
    }

    fn persist_orca_wallet_plugin_state(
        state_dir: Option<&std::path::Path>,
        pending: bool,
        version: Option<&str>,
        report_key: Option<Option<&str>>,
    ) {
        let Some(dir) = state_dir else {
            return;
        };
        let mut st = state::load_state(dir).unwrap_or_default();
        st.pending_orca_wallet_plugin = pending;
        if let Some(v) = version.map(str::trim).filter(|s| !s.is_empty()) {
            st.last_wallet_plugin_version = Some(v.to_owned());
        }
        if let Some(rk_opt) = report_key {
            st.last_install_report_key = rk_opt
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        let _ = state::save_state(dir, &st);
    }

    fn load_persisted_wallet_plugin_pending(&self) -> (bool, Option<String>) {
        if cfg!(test) && self.app_data_dir.is_none() {
            return (false, None);
        }
        let Some(dir) = self.effective_state_dir() else {
            return (false, None);
        };
        match state::load_state(&dir) {
            Some(st) => (st.pending_orca_wallet_plugin, st.last_install_report_key),
            None => (false, None),
        }
    }

    /// 每次启动安装助手（不依赖版本升级）独立自检持久化待补装标志：
    /// 若上次装机时用户提前关窗未完成 Orca 钱包插件注册，此时只要 Orca 正在运行立即秒级补齐并回传覆盖率；
    /// 若 Orca 仍未打开，则恢复主屏「同步开启钱包」提示气泡并挂起后台监听。
    pub async fn reconcile_pending_orca_wallet_plugin_on_startup(&self) {
        if self.bundle.manifest.stub || std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some() {
            return;
        }
        let Some(state_dir) = self.effective_state_dir() else {
            return;
        };
        let Some(persisted) = state::load_state(&state_dir) else {
            return;
        };
        if persisted.managed_lifecycle != ManagedLifecycle::Active
            || !persisted.pending_orca_wallet_plugin
        {
            return;
        }
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let Some(api_key) = credential::load_api_key().ok().flatten() else {
            return;
        };
        let orca_floor = self.effective_desktop_floor(ComponentId::Orca);
        let orca_app = match desktop::inspect_installed_desktop(ComponentId::Orca, &orca_floor) {
            DesktopInspection::Satisfied(app) | DesktopInspection::NeedsUpgrade { app, .. } => app,
            DesktopInspection::Missing => {
                Self::persist_orca_wallet_plugin_state(
                    Some(&state_dir),
                    false,
                    None,
                    Some(None),
                );
                self.state.lock().unwrap().orca_wallet_plugin_status =
                    OrcaWalletPluginUiStatus::None;
                return;
            }
        };
        let orca_ver = orca_app
            .version
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| orca_app.raw_version.clone());
        let _ = self
            .setup_orca_wallet_plugin_and_watch(
                &home,
                Some(orca_app.executable.as_path()),
                orca_ver.as_deref(),
                &api_key,
                true,
            )
            .await;
    }

    /// 窗口收到关闭请求时判断：仅当用户刚点了「打开 Orca」或后台监听已检测到 Orca 启动并正在执行
    /// 钱包插件注册收尾时，返回 `true` 让主窗口先 `hide()` 隐身完成剩余数秒的收尾再退出；
    /// 若 Orca 根本未启动，直接返回 `false` 立即退出，绝不在后台常驻。
    pub fn should_defer_exit_for_orca_plugin(&self) -> bool {
        use std::sync::atomic::Ordering;
        if !self.orca_plugin_activating_now.load(Ordering::SeqCst) {
            return false;
        }
        self.closing_deferred_exit
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn cancel_deferred_exit_flag(&self) {
        self.closing_deferred_exit
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// 等待当前正在执行的 Orca 钱包插件收尾完成（或最多等待 `max_wait` 超时），供关窗隐身退出路径调用。
    pub async fn wait_orca_plugin_drain_or_timeout(&self, max_wait: std::time::Duration) {
        use std::sync::atomic::Ordering;
        let deadline = tokio::time::Instant::now() + max_wait;
        while self.orca_plugin_activating_now.load(Ordering::SeqCst) {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let notified = self.orca_plugin_finish_notify.notified();
            if !self.orca_plugin_activating_now.load(Ordering::SeqCst) {
                break;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                break;
            }
        }
    }

    /// 供启动只读检测与单测共用的待确认更新说明构造器（零副作用、不下载、不改写配置）。
    fn build_pending_confirm_notice(
        from_version: &str,
        to_version: &str,
        persisted: &SetupStateFile,
        authorized_clis: &[ComponentId],
        rows_snapshot: &[ComponentRow],
        bundle_manifest: &crate::bundle::BundleManifest,
        tm_media_pending: tm_media::TmMediaPendingKind,
    ) -> Option<PostUpgradeNotice> {
        let mut items: Vec<String> = Vec::new();
        let mut pending_components: Vec<String> = Vec::new();

        let needs_config_migration = persisted.applied_config_revision < CURRENT_CONFIG_REVISION
            || persisted.pending_reconcile;
        if needs_config_migration {
            if persisted.applied_config_revision < 6
                && (authorized_clis.is_empty() || authorized_clis.contains(&ComponentId::Grok))
            {
                items.push("优化 Grok 模型显示名称（如 Grok 4.7）".into());
            }
            items.push("同步最新模型与客户端配置".into());
        }

        for row in rows_snapshot {
            if row.needs_upgrade {
                if row.id.is_cli()
                    && !authorized_clis.is_empty()
                    && !authorized_clis.contains(&row.id)
                {
                    continue;
                }
                let ver_suffix = bundle_manifest
                    .components
                    .get(&row.id)
                    .map(|m| m.version.trim())
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(" 至 v{v}"))
                    .unwrap_or_default();
                items.push(format!("升级 {}{ver_suffix}", row.id.title()));
                pending_components.push(row.id.title().to_owned());
            } else if row.id.is_cli()
                && !row.installed
                && row.status != StepStatus::Skipped
                && authorized_clis.contains(&row.id)
            {
                items.push(format!("新增支持 {}（可一键安装）", row.id.title()));
                pending_components.push(row.id.title().to_owned());
            }
        }

        match tm_media_pending {
            tm_media::TmMediaPendingKind::Install => {
                items.push("内置统一媒体工具（支持对话直接生图与生视频）".into());
                pending_components.push("统一媒体工具".into());
            }
            tm_media::TmMediaPendingKind::Upgrade => {
                items.push("升级内置统一媒体工具（优化生图与生视频体验）".into());
                pending_components.push("统一媒体工具".into());
            }
            tm_media::TmMediaPendingKind::None => {}
        }

        if items.is_empty() {
            return None;
        }

        Some(PostUpgradeNotice {
            from_version: from_version.to_owned(),
            to_version: to_version.to_owned(),
            title: "新功能待同步".into(),
            summary: "新功能待同步".into(),
            items,
            reconcile_status: ReconcileStatus::PendingConfirm,
            deferred_reason: None,
            pending_components,
        })
    }

    /// 新版启动后执行纯只读更新检测（绝不获取安装锁、绝不静默下载组件或覆写配置）：
    /// 1. 透出可能被系统钥匙串拦截的凭据读取异常至脱敏日志；
    /// 2. 初始化或反推 `setup-state.json` 三态生命周期；
    /// 3. 仅在已安装（`Active`）用户存在待同步配置、待升级组件、新增授权 CLI 或待同步 `tm-media` 时，
    ///    展示「新功能待同步」结构化确认卡片，等待用户点击「立即同步」或「稍后」。
    pub async fn handle_post_upgrade_startup(&self, handoff: Option<UpdateHandoff>) {
        if let Some(kr_err) = credential::take_last_keyring_error() {
            self.log
                .write_stage("WARN", "credential.keyring", kr_err, None);
        }
        if self.bundle.manifest.stub {
            return;
        }
        let Some(state_dir) = self.effective_state_dir() else {
            return;
        };
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let key_opt = credential::load_api_key().ok().flatten();
        let key_fp = key_opt.as_deref().map(|k| credential::key_fingerprint(k));
        let cur_ver = env!("CARGO_PKG_VERSION");

        let mut persisted = state::load_or_initialize_state(
            &state_dir,
            &home,
            key_fp.as_deref(),
            cur_ver,
        );

        let upgraded_from = handoff.as_ref().map(|h| h.from_version.clone()).or_else(|| {
            persisted
                .last_app_version
                .clone()
                .filter(|prev| update::is_newer_version(prev, cur_ver))
        });

        // 未完成首装或用户主动恢复过原配置：仅记录版本号，不弹更新提示、不动任何文件
        if persisted.managed_lifecycle != ManagedLifecycle::Active || key_opt.is_none() {
            if persisted.last_app_version.as_deref() != Some(cur_ver)
                || persisted.pending_reconcile
            {
                persisted.last_app_version = Some(cur_ver.to_owned());
                if persisted.managed_lifecycle != ManagedLifecycle::Active {
                    persisted.pending_reconcile = false;
                }
                let _ = state::save_state(&state_dir, &persisted);
            }
            return;
        }

        let api_key_fp = key_fp.unwrap_or_default();
        let (authorized_clis, rows_snapshot): (Vec<ComponentId>, Vec<ComponentRow>) = {
            let guard = self.state.lock().unwrap();
            let auth_list = if let Some(plan) = &guard.active_plan {
                plan.authorized_agents()
            } else if persisted.key_fingerprint.as_deref() == Some(api_key_fp.as_str())
                && !persisted.last_authorized_agents.is_empty()
            {
                persisted.last_authorized_agents.clone()
            } else {
                Vec::new()
            };
            (auth_list, guard.rows.values().cloned().collect())
        };

        let tm_media_pending = preflight::managed_bin_dir()
            .ok()
            .map(|bin_dir| {
                let target_clis: Vec<ComponentId> = authorized_clis
                    .iter()
                    .copied()
                    .filter(|&cid| {
                        let st = ccswitch::inspect_cli_config_state(&home, cid);
                        st.mode == ccswitch::CliConfigMode::TokenMatrix
                            && st.active_provider_id.is_some()
                    })
                    .collect();
                let effective_targets = if target_clis.is_empty() {
                    authorized_clis.as_slice()
                } else {
                    target_clis.as_slice()
                };
                tm_media::inspect_tm_media_pending_kind(
                    &self.bundle.root,
                    &bin_dir,
                    &home,
                    effective_targets,
                )
            })
            .unwrap_or(tm_media::TmMediaPendingKind::None);

        let from_label = upgraded_from.unwrap_or_else(|| cur_ver.to_owned());
        let notice = Self::build_pending_confirm_notice(
            &from_label,
            cur_ver,
            &persisted,
            &authorized_clis,
            &rows_snapshot,
            &self.bundle.manifest,
            tm_media_pending,
        );

        match notice {
            Some(n) => {
                let mut guard = self.state.lock().unwrap();
                guard.post_upgrade_notice = Some(n);
            }
            None => {
                if persisted.last_app_version.as_deref() != Some(cur_ver) {
                    persisted.last_app_version = Some(cur_ver.to_owned());
                    let _ = state::save_state(&state_dir, &persisted);
                }
            }
        }
    }

    /// 用户点击「确认」或退出阻塞的 CC Switch / Orca 后点击「一键应用」，执行环境同步与组件升级。
    pub async fn apply_deferred_reconcile(&self) -> Result<SetupSnapshot, String> {
        let Some(state_dir) = self.effective_state_dir() else {
            return Err("无法定位安装器状态目录".into());
        };
        let Some(home) = dirs::home_dir() else {
            return Err("无法定位用户主目录".into());
        };
        let key_fp = credential::load_api_key()
            .ok()
            .flatten()
            .map(|k| credential::key_fingerprint(&k));
        let cur_ver = env!("CARGO_PKG_VERSION");
        let persisted = state::load_or_initialize_state(
            &state_dir,
            &home,
            key_fp.as_deref(),
            cur_ver,
        );
        let from_label = {
            let guard = self.state.lock().unwrap();
            guard
                .post_upgrade_notice
                .as_ref()
                .map(|n| n.from_version.clone())
                .unwrap_or_else(|| cur_ver.to_owned())
        };
        self.reconcile_after_upgrade_inner(&state_dir, &home, &from_label, persisted)
            .await?;
        Ok(self.snapshot())
    }

    pub fn dismiss_post_upgrade_notice(&self) -> SetupSnapshot {
        {
            let mut guard = self.state.lock().unwrap();
            guard.post_upgrade_notice = None;
        }
        self.snapshot()
    }

    fn sync_tm_media_non_fatal(
        &self,
        bin_dir: &std::path::Path,
        home: &std::path::Path,
        target_clis: &[ComponentId],
        api_key: &str,
    ) -> bool {
        let before_hash = crate::bundle::sha256_file(&tm_media::managed_tm_media_path(bin_dir)).ok();
        let tm_path = match tm_media::install_tm_media_binary(&self.bundle.root, bin_dir) {
            Ok(Some(p)) => p,
            Ok(None) => return false,
            Err(err) => {
                self.log.write_stage(
                    "WARN",
                    "tm_media.install",
                    format!("安装统一媒体工具 tm-media 未完成（不影响主流程）: {err}"),
                    Some(api_key),
                );
                return false;
            }
        };
        let after_hash = crate::bundle::sha256_file(&tm_path).ok();
        let binary_changed = before_hash != after_hash;
        if target_clis.is_empty() {
            return binary_changed;
        }
        match tm_media::sync_tm_media_mcp_configs(home, &tm_path, target_clis) {
            Ok(summary) => {
                for warn in &summary.warnings {
                    self.log.write_stage(
                        "WARN",
                        "tm_media.mcp",
                        format!("注册统一媒体工具 MCP 跳过: {warn}"),
                        Some(api_key),
                    );
                }
                if !summary.updated.is_empty() {
                    let labels: Vec<&str> = summary.updated.iter().map(|c| c.title()).collect();
                    self.log.record(
                        format!(
                            "已为 {} 自动配置统一媒体工具（支持对话直接生图与生视频）",
                            labels.join(" / ")
                        ),
                        Some(api_key),
                    );
                }
                binary_changed || !summary.updated.is_empty()
            }
            Err(err) => {
                self.log.write_stage(
                    "WARN",
                    "tm_media.mcp",
                    format!("注册统一媒体工具 MCP 未完成（不影响主流程）: {err}"),
                    Some(api_key),
                );
                binary_changed
            }
        }
    }

    async fn reconcile_after_upgrade_inner(
        &self,
        state_dir: &PathBuf,
        home: &PathBuf,
        from_version: &str,
        mut persisted: SetupStateFile,
    ) -> Result<(), String> {
        let Ok(_gate_guard) = self.gate.try_lock() else {
            return Err("当前有其他安装或更新任务正在执行，请稍后再试".into());
        };

        let cur_ver = env!("CARGO_PKG_VERSION");
        let is_version_jump = from_version != cur_ver;

        {
            let mut guard = self.state.lock().unwrap();
            guard.post_upgrade_notice = Some(PostUpgradeNotice {
                from_version: from_version.to_owned(),
                to_version: cur_ver.to_owned(),
                title: "正在同步环境与配置…".into(),
                summary: "正在同步环境与配置…".into(),
                items: vec!["正在同步配置与组件，请稍候…".into()],
                reconcile_status: ReconcileStatus::Running,
                deferred_reason: None,
                pending_components: Vec::new(),
            });
        }

        // 未完成首装或用户主动恢复过原配置：绝不擅自写任何配置文件或静默装组件
        let key_opt = credential::load_api_key().ok().flatten();
        if persisted.managed_lifecycle != ManagedLifecycle::Active || key_opt.is_none() {
            persisted.last_app_version = Some(cur_ver.to_owned());
            persisted.pending_reconcile = false;
            let _ = state::save_state(state_dir, &persisted);
            let mut guard = self.state.lock().unwrap();
            guard.post_upgrade_notice = if is_version_jump {
                Some(PostUpgradeNotice {
                    from_version: from_version.to_owned(),
                    to_version: cur_ver.to_owned(),
                    title: "已完成本机同步".into(),
                    summary: "已完成本机同步".into(),
                    items: vec!["当前本机配置未受影响".into()],
                    reconcile_status: ReconcileStatus::Completed,
                    deferred_reason: None,
                    pending_components: Vec::new(),
                })
            } else {
                None
            };
            return Ok(());
        }

        let api_key = key_opt.unwrap();
        let site_cfg = self
            .fetch_and_cache_site_config_with_key(Some(&api_key))
            .await;
        self.refresh_local_inspection_with_config(&site_cfg).await;

        let mut actions_done: Vec<String> = Vec::new();
        let mut deferred_reasons: Vec<String> = Vec::new();
        let mut pending_components: Vec<String> = Vec::new();
        let mut has_error = false;

        // 确定本次受管授权 Agent 范围：优先采用在线 active_plan，断网时沿用同 keyFingerprint 的历史授权列表
        let active_plan_opt = {
            let guard = self.state.lock().unwrap();
            guard.active_plan.clone()
        };
        let authorized_clis: Vec<ComponentId> = if let Some(plan) = &active_plan_opt {
            plan.authorized_agents()
        } else if persisted.key_fingerprint.as_deref()
            == Some(credential::key_fingerprint(&api_key).as_str())
            && !persisted.last_authorized_agents.is_empty()
        {
            persisted.last_authorized_agents.clone()
        } else {
            Vec::new()
        };

        // 阶段 1：配置规则增量迁移（仅当 revision 递增或上次挂起）
        if persisted.applied_config_revision < CURRENT_CONFIG_REVISION || persisted.pending_reconcile
        {
            let ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
            let proxy_state = ccswitch::inspect_proxy_managed_state(home);

            if ccswitch_running && proxy_state.is_active_or_residual() {
                deferred_reasons
                    .push("检测到 CC Switch 本地代理正在运行，请先退出 CC Switch 后一键同步新版配置".into());
                pending_components.push("CC Switch 配置".into());
            } else if active_plan_opt.is_none() {
                // 离线或网关鉴权暂未返回模型规划时，严禁用默认空规划跑空写入并提前推进 applied_config_revision，
                // 挂起待下次联网自动完成无感迁移。
                deferred_reasons.push("网络未连通，暂缓同步新版模型目录配置，下次联网自动补迁".into());
                pending_components.push("模型目录配置".into());
            } else if !authorized_clis.is_empty() {
                let base_selection = active_plan_opt
                    .as_ref()
                    .map(|p| p.to_agent_selection_with_site(Some(&site_cfg)))
                    .unwrap_or_default();

                // 严格尊重用户在 CC Switch 中切走的其他供应商：仅对当前仍处于 TokenMatrix 模式的 CLI 做增量同步
                let mut selective = ccswitch::AgentSelection {
                    codex_model: None,
                    codex_models: Vec::new(),
                    codex_remote_catalog_url: None,
                    claude_model: None,
                    claude_tiers: ccswitch::ClaudeTierModels::default(),
                    claude_catalog: Vec::new(),
                    claude_gateway_discovery_enabled: false,
                    agy_model: None,
                    grok_model: None,
                };
                let mut any_active_tm = false;
                let mut codex_active_tm = false;
                let mut claude_active_tm = false;
                for &cid in &authorized_clis {
                    let cfg_state = ccswitch::inspect_cli_config_state(home, cid);
                    // 仅当真实检测到 Live 指向 Token Matrix（active_provider_id 有值）时才做增量刷新，
                    // 绝不向用户切走或空目录的 CLI 越权覆写配置。
                    if cfg_state.mode == ccswitch::CliConfigMode::TokenMatrix
                        && cfg_state.active_provider_id.is_some()
                    {
                        any_active_tm = true;
                        match cid {
                            ComponentId::Codex => {
                                codex_active_tm = true;
                                selective.codex_model = base_selection.codex_model.clone();
                                selective.codex_models = base_selection.codex_models.clone();
                                selective.codex_remote_catalog_url =
                                    base_selection.codex_remote_catalog_url.clone();
                            }
                            ComponentId::Claude => {
                                claude_active_tm = true;
                                selective.claude_model = base_selection.claude_model.clone();
                                selective.claude_tiers = base_selection.claude_tiers.clone();
                                selective.claude_catalog = base_selection.claude_catalog.clone();
                                selective.claude_gateway_discovery_enabled =
                                    base_selection.claude_gateway_discovery_enabled;
                            }
                            ComponentId::Agy => {
                                selective.agy_model = base_selection.agy_model.clone();
                            }
                            ComponentId::Grok => {
                                selective.grok_model = base_selection.grok_model.clone();
                            }
                            _ => {}
                        }
                    }
                }

                let local_app_for_path = dirs::data_local_dir();
                let official_dirs =
                    preflight::official_cli_path_dirs(home, local_app_for_path.as_deref());
                let _ = env::ensure_user_paths(&official_dirs);

                if any_active_tm {
                    let mut effective_running = ccswitch_running;
                    if effective_running
                        && !proxy_state.is_active_or_residual()
                        && desktop::stop_desktop_process_gracefully(ComponentId::Ccswitch).await
                    {
                        effective_running = false;
                    }
                    match ccswitch::seed_silent_configuration_with_state(
                        home,
                        &api_key,
                        &selective,
                        effective_running,
                    ) {
                        Ok(seed_summary) => {
                            if seed_summary.cleaned_legacy_codex_providers > 0 {
                                self.log.record(
                                    format!(
                                        "[CC Switch 清理] 已清理 {} 张历史重复 Token Matrix Codex 旧卡",
                                        seed_summary.cleaned_legacy_codex_providers
                                    ),
                                    Some(&api_key),
                                );
                            }
                            // 若当前账号启用了 Codex/Claude 且对应在线目录服务端尚未切流就绪，
                            // 先完成其余配置同步（友好名、settings.local.json 清洗等）但暂缓推进修订号，
                            // 待官网 /api/catalog/* 与网关入口上线后下次启动自动补完动态发现切换。
                            let codex_remote_pending =
                                codex_active_tm && selective.codex_remote_catalog_url.is_none();
                            let claude_discovery_pending =
                                claude_active_tm && !selective.claude_gateway_discovery_enabled;
                            if codex_remote_pending || claude_discovery_pending {
                                actions_done.push("已同步最新模型与客户端配置".into());
                                self.log.record(
                                    format!(
                                        "[升级收敛] 基础配置已同步；在线目录尚未全部就绪 (codex_pending={codex_remote_pending}, claude_pending={claude_discovery_pending})，暂缓推进配置修订号以便上线后自动补迁"
                                    ),
                                    Some(&api_key),
                                );
                            } else {
                                persisted.applied_config_revision = CURRENT_CONFIG_REVISION;
                                actions_done.push("已同步最新模型与客户端配置".into());
                                self.log.record(
                                    format!(
                                        "[升级收敛] 已完成配置修订 v{} 非破坏性增量同步",
                                        CURRENT_CONFIG_REVISION
                                    ),
                                    Some(&api_key),
                                );
                            }
                        }
                        Err(e) => {
                            has_error = true;
                            deferred_reasons.push(format!("配置自动同步待完成: {e}"));
                            self.log.write_stage(
                                "WARN",
                                "upgrade.reconcile.config",
                                format!("升级后配置同步未完成: {e}"),
                                Some(&api_key),
                            );
                        }
                    }
                } else {
                    // 用户已将全部 CLI 切至其他供应商，不抢占但推进配置修订号
                    persisted.applied_config_revision = CURRENT_CONFIG_REVISION;
                }
            }
        }

        // 阶段 2：按最新最低版本要求巡检并按需单组件补齐（达标组件 0 字节下载）
        let rows_snapshot: Vec<ComponentRow> = {
            let guard = self.state.lock().unwrap();
            guard.rows.values().cloned().collect()
        };
        let local_app_data = dirs::data_local_dir();

        for row in rows_snapshot {
            if !row.needs_upgrade {
                continue;
            }
            if row.id.is_cli() && !authorized_clis.is_empty() && !authorized_clis.contains(&row.id) {
                continue;
            }
            let Some(meta) = self.bundle.manifest.components.get(&row.id).cloned() else {
                continue;
            };

            if row.id.is_cli() {
                let artifact_res = if self.bundle.is_thin() {
                    crate::bundle::downloader::ensure_component(
                        &self.bundle.manifest,
                        row.id,
                        &meta,
                        None,
                        Arc::new(|_| {}),
                    )
                    .await
                } else {
                    self.bundle.verify_artifact(row.id)
                };

                match artifact_res {
                    Ok(src_path) => {
                        match cli::install_cli_official(
                            row.id,
                            &src_path,
                            &meta.format,
                            &meta.version,
                            &self.bundle.manifest.target,
                            home,
                            local_app_data.as_deref(),
                        ) {
                            Ok(installed) => {
                                if verify::verify_cli_version(row.id, &installed.binary_path)
                                    .await
                                    .is_ok()
                                {
                                    actions_done.push(format!(
                                        "已自动升级 {} 至 v{}",
                                        row.id.title(),
                                        meta.version
                                    ));
                                    self.log.record(
                                        format!(
                                            "[升级收敛] 已按新版本要求静默升级 {} 至 v{}",
                                            row.id.title(),
                                            meta.version
                                        ),
                                        Some(&api_key),
                                    );
                                } else {
                                    has_error = true;
                                    pending_components.push(row.id.title().to_owned());
                                }
                            }
                            Err(e) => {
                                has_error = true;
                                pending_components.push(row.id.title().to_owned());
                                deferred_reasons
                                    .push(format!("{} 自动升级未完成: {e}", row.id.title()));
                            }
                        }
                    }
                    Err(e) => {
                        // 断网或拉取失败时绝不崩溃，保留旧版可用并挂起待联网重试
                        pending_components.push(row.id.title().to_owned());
                        deferred_reasons.push(format!(
                            "{} 需联网补齐至兼容版本（当前继续使用旧版）: {e}",
                            row.id.title()
                        ));
                    }
                }
            } else {
                // 桌面端组件（CC Switch / Orca）：严禁强杀用户正在使用的桌面窗口
                let is_running = desktop::is_desktop_process_running(row.id);
                let mut effective_meta = meta.clone();
                if row.id == ComponentId::Orca && self.bundle.is_thin() {
                    if let Some(latest_meta) =
                        crate::bundle::downloader::resolve_latest_remote_artifact(
                            &self.bundle.manifest,
                            row.id,
                            &meta,
                        )
                        .await
                    {
                        effective_meta = latest_meta;
                    }
                }

                let artifact_res = if self.bundle.is_thin() {
                    crate::bundle::downloader::ensure_component(
                        &self.bundle.manifest,
                        row.id,
                        &effective_meta,
                        None,
                        Arc::new(|_| {}),
                    )
                    .await
                } else {
                    self.bundle.verify_artifact(row.id)
                };

                match artifact_res {
                    Ok(src_path) => {
                        if is_running {
                            // 已后台预下载验签入库完毕，温柔提示退出后一键升级
                            pending_components.push(row.id.title().to_owned());
                            deferred_reasons.push(format!(
                                "{} 正在运行（新安装包已在后台就绪），退出后点击「一键应用」即可完成升级",
                                row.id.title()
                            ));
                        } else {
                            let floor = self.effective_desktop_floor(row.id);
                            match desktop::install_desktop_artifact(
                                row.id,
                                &src_path,
                                &effective_meta.format,
                                &effective_meta.version,
                                &floor,
                            )
                            .await
                            {
                                Ok(_) => {
                                    actions_done.push(format!(
                                        "已自动升级 {} 至 v{}",
                                        row.id.title(),
                                        effective_meta.version
                                    ));
                                }
                                Err(e) => {
                                    has_error = true;
                                    pending_components.push(row.id.title().to_owned());
                                    deferred_reasons
                                        .push(format!("{} 自动升级未完成: {e}", row.id.title()));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        pending_components.push(row.id.title().to_owned());
                        deferred_reasons.push(format!(
                            "{} 需联网补齐新版本安装包: {e}",
                            row.id.title()
                        ));
                    }
                }
            }
        }

        // 阶段 2B：升级收敛后同步安装/更新内置统一媒体工具 tm-media 并幂等注册至活跃 Token Matrix CLI
        let mut config_or_mcp_updated = actions_done
            .iter()
            .any(|s| s.contains("配置"));
        if let Ok(bin_dir) = preflight::managed_bin_dir() {
            let active_tm_clis: Vec<ComponentId> = authorized_clis
                .iter()
                .copied()
                .filter(|&cid| {
                    let st = ccswitch::inspect_cli_config_state(home, cid);
                    st.mode == ccswitch::CliConfigMode::TokenMatrix
                        && st.active_provider_id.is_some()
                })
                .collect();
            let mcp_targets = if active_tm_clis.is_empty() {
                authorized_clis.as_slice()
            } else {
                active_tm_clis.as_slice()
            };
            if self.sync_tm_media_non_fatal(&bin_dir, home, mcp_targets, &api_key) {
                actions_done.push("已配置统一媒体工具（支持对话直接生图与生视频）".into());
                config_or_mcp_updated = true;
            }
        }

        // 阶段 2C：升级收敛后同步核验并安装/补装 Token Matrix Orca 钱包插件（支持 COS 优先离线兜底与打开 Orca 后自动补装）
        let orca_floor = self.effective_desktop_floor(ComponentId::Orca);
        if let DesktopInspection::Satisfied(orca_app) =
            desktop::inspect_installed_desktop(ComponentId::Orca, &orca_floor)
        {
            let orca_ver = orca_app
                .version
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| orca_app.raw_version.clone());
            let wallet_res = self
                .setup_orca_wallet_plugin_and_watch(
                    home,
                    Some(orca_app.executable.as_path()),
                    orca_ver.as_deref(),
                    &api_key,
                    true,
                )
                .await;
            match wallet_res.outcome {
                orca_plugin::OrcaWalletPluginOutcome::Installed => {
                    actions_done.push("已安装 Token Matrix Orca 钱包插件".into());
                }
                orca_plugin::OrcaWalletPluginOutcome::HostNotReady => {
                    actions_done.push("已就绪 Orca 钱包插件（打开 Orca 后自动启用）".into());
                }
                orca_plugin::OrcaWalletPluginOutcome::AlreadyReady
                | orca_plugin::OrcaWalletPluginOutcome::Skipped => {}
            }
        }

        if !actions_done.is_empty() {
            self.refresh_local_inspection_with_config(&site_cfg).await;
        }

        // 检测老用户升级后新增已授权但尚未安装的 CLI（例如新增 Grok Build），
        // 不强制后台静默下大包，也不挂起阻塞状态，而是清晰提示用户点击主按钮一键补齐。
        let newly_available_clis: Vec<String> = {
            let guard = self.state.lock().unwrap();
            ComponentId::CLIS
                .into_iter()
                .filter(|cid| {
                    authorized_clis.contains(cid)
                        && guard
                            .rows
                            .get(cid)
                            .is_some_and(|r| !r.installed && !r.needs_upgrade && r.status != StepStatus::Skipped)
                })
                .map(|cid| cid.title().to_owned())
                .collect()
        };

        let still_pending = !deferred_reasons.is_empty() || !pending_components.is_empty();
        if let Some(latest_disk) = state::load_state(state_dir) {
            persisted.pending_orca_wallet_plugin = latest_disk.pending_orca_wallet_plugin;
            persisted.last_wallet_plugin_version = latest_disk.last_wallet_plugin_version;
            persisted.last_install_report_key = latest_disk.last_install_report_key;
        }
        persisted.last_app_version = Some(cur_ver.to_owned());
        persisted.pending_reconcile = still_pending;
        if !authorized_clis.is_empty() {
            persisted.last_authorized_agents = authorized_clis;
        }
        persisted.key_fingerprint = Some(credential::key_fingerprint(&api_key));
        let _ = state::save_state(state_dir, &persisted);

        let notice = if still_pending {
            let mut items = deferred_reasons.clone();
            if items.is_empty() {
                items.push("部分环境更新尚未完成，请稍后重试".into());
            }
            PostUpgradeNotice {
                from_version: from_version.to_owned(),
                to_version: cur_ver.to_owned(),
                title: "部分更新待完成".into(),
                summary: format!(
                    "有 {} 项环境同步待应用",
                    pending_components.len().max(1)
                ),
                items,
                reconcile_status: if has_error {
                    ReconcileStatus::NeedsAttention
                } else {
                    ReconcileStatus::Deferred
                },
                deferred_reason: Some(deferred_reasons.join("；")),
                pending_components,
            }
        } else if is_version_jump || !actions_done.is_empty() || !newly_available_clis.is_empty() {
            let mut items = actions_done;
            if !newly_available_clis.is_empty() {
                items.push(format!(
                    "新增支持 {}（点击主按钮即可补齐安装）",
                    newly_available_clis.join("、")
                ));
            }
            if config_or_mcp_updated {
                items.push("若已打开 Orca，重启即可生效".into());
            }
            if items.is_empty() {
                items.push("本机工具与配置均已就绪".into());
            }
            let title = "已完成本机同步".to_owned();
            PostUpgradeNotice {
                from_version: from_version.to_owned(),
                to_version: cur_ver.to_owned(),
                summary: title.clone(),
                title,
                items,
                reconcile_status: ReconcileStatus::Completed,
                deferred_reason: None,
                pending_components: Vec::new(),
            }
        } else {
            let mut guard = self.state.lock().unwrap();
            guard.post_upgrade_notice = None;
            return Ok(());
        };

        let mut guard = self.state.lock().unwrap();
        guard.post_upgrade_notice = Some(notice);
        Ok(())
    }


    /// 拉取官网最新安装器动态配置（精选主模型清单 + AI 修复 SKILL）并并发探活 Codex/Claude 在线目录，
    /// 离线或异常时回退缓存/内置默认值。
    async fn fetch_and_cache_site_config(&self) -> InstallerSiteConfig {
        self.fetch_and_cache_site_config_with_key(None).await
    }

    async fn fetch_and_cache_site_config_with_key(
        &self,
        api_key: Option<&str>,
    ) -> InstallerSiteConfig {
        let site_root = auth::effective_website_root();
        let gw_root = models::effective_gateway_root();
        let gw_v1 = models::effective_gateway_openai_v1();
        let cfg_res = site_config::fetch_installer_config(&site_root).await;
        let (mut cfg, fetch_err) = match cfg_res {
            Ok(c) => (c, None),
            Err(err) => {
                let fallback = self
                    .state
                    .lock()
                    .unwrap()
                    .site_config
                    .clone()
                    .unwrap_or_default();
                (fallback, Some(err))
            }
        };
        if let Some(err) = fetch_err {
            self.log.write_stage(
                "INFO",
                "site_config",
                format!("拉取官网安装器配置未连通，使用内置默认配置: {err}"),
                None,
            );
        }
        let expected_codex: Vec<String> = cfg
            .probe_models
            .gpt
            .iter()
            .map(|m| m.id.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let expected_claude: Vec<String> = cfg
            .probe_models
            .claude
            .iter()
            .map(|m| m.id.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let (codex_catalog_url, claude_discovery_enabled) = tokio::join!(
            site_config::probe_codex_gateway_discovery(&gw_v1, api_key, &expected_codex),
            site_config::probe_claude_gateway_discovery(&gw_root, api_key, &expected_claude),
        );
        cfg.codex_remote_catalog_url = codex_catalog_url;
        cfg.claude_gateway_discovery_enabled = claude_discovery_enabled;
        let mut guard = self.state.lock().unwrap();
        guard.site_config = Some(cfg.clone());
        cfg
    }

    /// 解析指定组件当前生效的版本区间 `[min_version, max_version]`：
    /// - CLI 组件（Codex / Claude / Antigravity）：优先采信网关服务下发的 `clientConstraints`；
    ///   服务端该侧留空时绝不拿写死的最新版卡用户，仅保留防假旧版/占位脚本的极低底线（Codex 另有完整本地包校验）。
    /// - 桌面端组件（CC Switch / Orca）：服务端显式下发时优先采信，否则沿用内置清单基线。
    pub(crate) fn effective_version_bounds(
        &self,
        id: ComponentId,
    ) -> (Option<String>, Option<String>) {
        let site_cfg = self.state.lock().unwrap().site_config.clone();
        self.effective_version_bounds_with_cfg(id, site_cfg.as_ref())
    }

    fn effective_version_bounds_with_cfg(
        &self,
        id: ComponentId,
        site_cfg: Option<&InstallerSiteConfig>,
    ) -> (Option<String>, Option<String>) {
        let (remote_min, remote_max) = site_cfg
            .and_then(|cfg| cfg.client_constraints.for_component(id))
            .map(|c| c.normalized())
            .map(|c| (c.min_version, c.max_version))
            .unwrap_or((None, None));

        match id {
            ComponentId::Codex => (remote_min.or_else(|| Some("0.1.0".into())), remote_max),
            ComponentId::Claude => (
                Some(cli::clamp_claude_min_version(remote_min.as_deref())),
                remote_max,
            ),
            ComponentId::Agy => (remote_min.or_else(|| Some("1.0.0".into())), remote_max),
            ComponentId::Grok => (remote_min.or_else(|| Some("1.0.0".into())), remote_max),
            ComponentId::Ccswitch => {
                let fallback = self
                    .bundle
                    .manifest
                    .components
                    .get(&id)
                    .map(|m| m.minimum_version.clone());
                (remote_min.or(fallback), remote_max)
            }
            ComponentId::Orca => {
                let fallback = self
                    .bundle
                    .manifest
                    .components
                    .get(&id)
                    .map(|m| m.minimum_version.clone());
                (remote_min.or(fallback), remote_max)
            }
        }
    }

    fn effective_desktop_floor(&self, id: ComponentId) -> String {
        let (min_opt, _) = self.effective_version_bounds(id);
        min_opt.unwrap_or_else(|| "0.0.0".into())
    }

    /// 统一枚举本机 CLI 候选路径（官方受管目录优先，其次登录 Shell PATH 首命中），
    /// 保证首页预检与安装期零流量复用走完全一致的发现顺序。
    fn discover_cli_candidates(
        id: ComponentId,
        home: &std::path::Path,
        local_app_data: Option<&std::path::Path>,
    ) -> Vec<(PathBuf, &'static str)> {
        let official_bin = cli::official_cli_binary_path(id, home, local_app_data);
        let mut list = Vec::new();
        if official_bin.is_file() {
            let method = if id == ComponentId::Codex {
                "official_standalone"
            } else {
                "official_native"
            };
            list.push((official_bin, method));
        }
        if let Some(shell_hit) = env::resolve_first_in_user_shell(id.as_str(), home) {
            if !list.iter().any(|(p, _)| p == &shell_hit) {
                let method = Self::classify_cli_install_method(id, &shell_hit, home, local_app_data);
                list.push((shell_hit, method));
            }
        }
        list
    }

    fn classify_cli_install_method(
        id: ComponentId,
        binary_path: &std::path::Path,
        home: &std::path::Path,
        local_app_data: Option<&std::path::Path>,
    ) -> &'static str {
        let official = cli::official_cli_binary_path(id, home, local_app_data);
        let canon_bin =
            std::fs::canonicalize(binary_path).unwrap_or_else(|_| binary_path.to_path_buf());
        let canon_official = std::fs::canonicalize(&official).unwrap_or(official);
        let same_official = if cfg!(windows) {
            canon_bin
                .to_string_lossy()
                .eq_ignore_ascii_case(&canon_official.to_string_lossy())
        } else {
            canon_bin == canon_official
        };
        if same_official {
            return if id == ComponentId::Codex {
                "official_standalone"
            } else {
                "official_native"
            };
        }
        let s = binary_path.to_string_lossy().to_ascii_lowercase();
        if s.contains("homebrew") || s.contains("/usr/local/") {
            "external_brew"
        } else if s.contains("npm") || s.contains("node") {
            "external_npm"
        } else {
            "external_other"
        }
    }

    fn same_binary_path(a: &std::path::Path, b: &std::path::Path) -> bool {
        let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
        let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
        if cfg!(windows) {
            ca.to_string_lossy().eq_ignore_ascii_case(&cb.to_string_lossy())
        } else {
            ca == cb
        }
    }

    /// AI 自愈 / 手动修复复验期动态重解析当前生效的 CLI 二进制：
    /// 依次检查受管 `bin_dir`、官方标准路径、用户登录 Shell PATH 首命中及旧 `fallback_bin`，
    /// 优先选用满足复用契约（版本下限/非脚本包装/Codex 完整包）的最新健康二进制，避免锁死修复前的旧路径。
    async fn resolve_active_cli_after_repair(
        &self,
        id: ComponentId,
        bin_dir: &std::path::Path,
        home: &std::path::Path,
        fallback_bin: Option<&std::path::Path>,
    ) -> Option<ResolvedCliBinary> {
        let local_app = dirs::data_local_dir();
        let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();
        let mut push_unique = |path: PathBuf| {
            if !path.is_file() {
                return;
            }
            if candidates
                .iter()
                .any(|(existing, _)| Self::same_binary_path(existing, &path))
            {
                return;
            }
            let method = Self::classify_cli_install_method(id, &path, home, local_app.as_deref());
            candidates.push((path, method));
        };

        if let Some(managed) = cli::detect_managed_cli(id, bin_dir) {
            push_unique(managed);
        }
        push_unique(cli::official_cli_binary_path(id, home, local_app.as_deref()));
        if let Some(shell_hit) = env::resolve_first_in_user_shell(id.as_str(), home) {
            push_unique(shell_hit);
        }
        if let Some(fb) = fallback_bin {
            push_unique(fb.to_path_buf());
        }

        let (min_ver, max_ver) = self.effective_version_bounds(id);
        let mut first_versioned: Option<ResolvedCliBinary> = None;

        for (cand_path, method) in &candidates {
            if let Ok(ver_out) = verify::verify_cli_version(id, cand_path).await {
                match cli::evaluate_cli_reuse(
                    id,
                    cand_path,
                    &ver_out,
                    min_ver.as_deref(),
                    max_ver.as_deref(),
                    method,
                ) {
                    cli::CliReuseDecision::Reuse {
                        binary_path,
                        version,
                        install_method,
                    } => {
                        return Some(ResolvedCliBinary {
                            binary_path,
                            version: Some(version),
                            install_method,
                        });
                    }
                    cli::CliReuseDecision::NeedsInstall {
                        existing_version, ..
                    } => {
                        if first_versioned.is_none() {
                            first_versioned = Some(ResolvedCliBinary {
                                binary_path: cand_path.clone(),
                                version: existing_version,
                                install_method: method,
                            });
                        }
                    }
                }
            }
        }

        if let Some(found) = first_versioned {
            return Some(found);
        }
        candidates.into_iter().next().map(|(binary_path, install_method)| ResolvedCliBinary {
            binary_path,
            version: None,
            install_method,
        })
    }

    /// 在自动 AI 自愈或手动 AI 修复复验通过后，同步刷新组件路径、真实版本号、遥测字段及四关门禁状态，
    /// 消除报告仍残留修复前旧版号与失败 Gate 的监控失真。
    async fn sync_cli_metadata_after_repair(
        &self,
        id: ComponentId,
        resolved: &ResolvedCliBinary,
        home: &std::path::Path,
        probe_ok_count: usize,
        probe_total: usize,
        healed_by_ai: bool,
        mark_config_gate_ok: bool,
    ) {
        self.record_path(id, resolved.binary_path.clone());
        let resolved_display = resolved.binary_path.display().to_string();
        self.set_component_telemetry(
            id,
            None,
            Some(resolved.install_method),
            Some(resolved_display),
            None,
        );
        self.update_row_with_version(
            id,
            StepStatus::Ready,
            resolved.version.clone(),
            format!("已就绪 · 已验收 {probe_ok_count}/{probe_total} 个主要模型"),
        );

        let (mut gate1, gate1_path) =
            verify::verify_gate1_shell_entry(id, &resolved.binary_path, home);
        if gate1.ok {
            if healed_by_ai {
                gate1.healed_by_ai = Some(true);
            }
            if let Some(rp) = gate1_path {
                self.set_component_telemetry(
                    id,
                    None,
                    None,
                    Some(rp.display().to_string()),
                    None,
                );
            }
        }
        self.record_component_gate(id, gate1);

        let mut gate2 = verify::verify_gate2_integrity_and_daemon(id, &resolved.binary_path).await;
        if gate2.ok && healed_by_ai {
            gate2.healed_by_ai = Some(true);
        }
        self.record_component_gate(id, gate2);

        if mark_config_gate_ok {
            self.record_component_gate(
                id,
                InstallGateReport {
                    gate: "config".into(),
                    ok: true,
                    healed_by_ai: healed_by_ai.then_some(true),
                    code: healed_by_ai.then(|| "gate3_config_conflict".into()),
                    message: Some(if healed_by_ai {
                        "AI 修复后配置清洁".into()
                    } else {
                        "配置清洁".into()
                    }),
                },
            );
        }

        self.record_component_gate(
            id,
            InstallGateReport {
                gate: "probe".into(),
                ok: probe_total > 0 && probe_ok_count == probe_total,
                healed_by_ai: healed_by_ai.then_some(true),
                code: if probe_total > 0 && probe_ok_count == probe_total && !healed_by_ai {
                    None
                } else {
                    Some("gate4_model_probe".into())
                },
                message: Some(format!("{probe_ok_count}/{probe_total} 主模型通过")),
            },
        );
    }

    async fn inspect_single_cli_local(
        &self,
        id: ComponentId,
        home: &std::path::Path,
        local_app_data: Option<&std::path::Path>,
        site_cfg: Option<&InstallerSiteConfig>,
    ) -> (bool, Option<String>, bool, Option<String>, Option<PathBuf>) {
        let (min_ver, max_ver) = self.effective_version_bounds_with_cfg(id, site_cfg);
        let candidates = Self::discover_cli_candidates(id, home, local_app_data);
        let mut first_upgrade: Option<(Option<String>, String, PathBuf)> = None;

        for (cand_path, method) in candidates {
            if let Ok(ver_out) = verify::verify_cli_version(id, &cand_path).await {
                match cli::evaluate_cli_reuse(
                    id,
                    &cand_path,
                    &ver_out,
                    min_ver.as_deref(),
                    max_ver.as_deref(),
                    method,
                ) {
                    cli::CliReuseDecision::Reuse {
                        binary_path,
                        version,
                        ..
                    } => {
                        return (true, Some(version), false, None, Some(binary_path));
                    }
                    cli::CliReuseDecision::NeedsInstall {
                        existing_version,
                        reason,
                    } => {
                        if first_upgrade.is_none() {
                            first_upgrade = Some((existing_version, reason, cand_path));
                        }
                    }
                }
            }
        }

        if let Some((existing_version, reason, path)) = first_upgrade {
            (false, existing_version, true, Some(reason), Some(path))
        } else {
            (false, None, false, None, None)
        }
    }

    /// 异步拉取官网动态配置（含网关客户端版本限制）并并行实测本机 CLI 与桌面端真实版本，
    /// 使首页状态展示与安装期复用/升级判定完全一致。
    pub async fn refresh_local_inspection(&self) {
        if self.bundle.manifest.stub {
            return;
        }
        let site_cfg = self.fetch_and_cache_site_config().await;
        self.refresh_local_inspection_with_config(&site_cfg).await;
    }

    async fn refresh_local_inspection_with_config(&self, site_cfg: &InstallerSiteConfig) {
        if self.bundle.manifest.stub {
            return;
        }
        {
            let guard = self.state.lock().unwrap();
            if guard.running {
                return;
            }
        }
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let local_app = dirs::data_local_dir();

        let (codex_res, claude_res, agy_res, grok_res) = tokio::join!(
            self.inspect_single_cli_local(
                ComponentId::Codex,
                &home,
                local_app.as_deref(),
                Some(site_cfg),
            ),
            self.inspect_single_cli_local(
                ComponentId::Claude,
                &home,
                local_app.as_deref(),
                Some(site_cfg),
            ),
            self.inspect_single_cli_local(
                ComponentId::Agy,
                &home,
                local_app.as_deref(),
                Some(site_cfg),
            ),
            self.inspect_single_cli_local(
                ComponentId::Grok,
                &home,
                local_app.as_deref(),
                Some(site_cfg),
            ),
        );

        let desktop_res: Vec<(ComponentId, DesktopInspection, Option<String>)> =
            ComponentId::DESKTOPS
                .into_iter()
                .filter_map(|id| {
                    let meta = self.bundle.manifest.components.get(&id)?;
                    let (floor_opt, _) =
                        self.effective_version_bounds_with_cfg(id, Some(site_cfg));
                    let floor = floor_opt.as_deref().unwrap_or(meta.minimum_version.as_str());
                    let insp = desktop::inspect_installed_desktop(id, floor);
                    Some((id, insp, Some(meta.version.clone())))
                })
                .collect();

        let mut guard = self.state.lock().unwrap();
        if guard.running {
            return;
        }

        for (id, (satisfied, inst_ver, needs_up, reason, exe_opt)) in [
            (ComponentId::Codex, codex_res),
            (ComponentId::Claude, claude_res),
            (ComponentId::Agy, agy_res),
            (ComponentId::Grok, grok_res),
        ] {
            let target_ver = self
                .bundle
                .manifest
                .components
                .get(&id)
                .map(|c| c.version.clone());
            if let Some(exe) = exe_opt.as_ref() {
                if satisfied {
                    guard.installed_paths.insert(id, exe.clone());
                } else {
                    guard.installed_paths.remove(&id);
                }
            } else {
                guard.installed_paths.remove(&id);
            }
            if let Some(row) = guard.rows.get_mut(&id) {
                if row.status != StepStatus::Pending {
                    continue;
                }
                row.installed = satisfied;
                row.installed_version = inst_ver.clone();
                row.needs_upgrade = needs_up;
                row.upgrade_reason = reason;
                if let Some(exe) = exe_opt.as_ref() {
                    row.install_path = Some(display_install_location(id, exe));
                }
                if satisfied {
                    if let Some(ver) = inst_ver {
                        row.version = Some(ver);
                    }
                    if row.detail.is_empty() || row.detail == "连接密钥后自动配置" {
                        row.detail = "已安装".into();
                    }
                } else if needs_up {
                    row.version = target_ver.clone();
                    row.detail = match (inst_ver.as_deref(), target_ver.as_deref()) {
                        (Some(cur), Some(tgt)) => format!("当前 v{cur}，需升级至 v{tgt}"),
                        (_, Some(tgt)) => format!("旧版需升级至 v{tgt}"),
                        _ => "需升级".into(),
                    };
                } else {
                    row.version = target_ver;
                }
            }
        }

        for (id, insp, target_ver) in desktop_res {
            match insp {
                DesktopInspection::Satisfied(app) => {
                    let ver = app
                        .raw_version
                        .clone()
                        .or_else(|| target_ver.clone())
                        .unwrap_or_default();
                    let loc = display_install_location(id, &app.executable);
                    guard.installed_paths.insert(id, app.executable);
                    if let Some(row) = guard.rows.get_mut(&id) {
                        if row.status != StepStatus::Pending {
                            continue;
                        }
                        row.installed = true;
                        row.installed_version = Some(ver.clone());
                        row.needs_upgrade = false;
                        row.upgrade_reason = None;
                        row.version = Some(ver.clone());
                        row.install_path = Some(loc);
                        row.detail = format!("本机已安装 v{ver}");
                    }
                }
                DesktopInspection::NeedsUpgrade { app, reason, .. } => {
                    let loc = display_install_location(id, &app.executable);
                    guard.installed_paths.remove(&id);
                    if let Some(row) = guard.rows.get_mut(&id) {
                        if row.status != StepStatus::Pending {
                            continue;
                        }
                        row.installed = false;
                        row.installed_version = app.raw_version.clone();
                        row.needs_upgrade = true;
                        row.upgrade_reason = Some(reason);
                        row.version = target_ver.clone();
                        row.install_path = Some(loc);
                        row.detail = match (app.raw_version.as_deref(), target_ver.as_deref()) {
                            (Some(cur), Some(tgt)) if !cur.trim().is_empty() => {
                                format!("当前 v{cur}，需升级至 v{tgt}")
                            }
                            (_, Some(tgt)) => format!("旧版需升级至 v{tgt}"),
                            _ => "需升级".into(),
                        };
                    }
                }
                DesktopInspection::Missing => {
                    guard.installed_paths.remove(&id);
                    if let Some(row) = guard.rows.get_mut(&id) {
                        if row.status != StepStatus::Pending {
                            continue;
                        }
                        row.installed = false;
                        row.installed_version = None;
                        row.needs_upgrade = false;
                        row.upgrade_reason = None;
                        row.version = target_ver;
                        row.detail = "待安装".into();
                    }
                }
            }
        }
    }

    /// 获取前端「AI 修复」弹窗所需的最新服务端 SKILL 与可点选故障预设。
    pub async fn get_repair_config(&self) -> InstallerRepairConfig {
        self.fetch_and_cache_site_config().await.repair
    }

    /// 使用 C 端官网邮箱与密码登录，自动拉取用户专属 API Key 并完成模型规划后安全落盘。
    pub async fn login_with_email(
        &self,
        req: EmailLoginRequest,
    ) -> Result<SetupSnapshot, LoginErrorPayload> {
        let _guard = self.gate.try_lock().map_err(|_| {
            LoginErrorPayload::new("BUSY", "安装流程正在执行中，请待完成后再切换账号")
        })?;

        let auth_res = auth::login_and_fetch_api_key(&req, &self.log).await?;
        let mut plan = models::verify_key_and_plan(&auth_res.api_key, &self.log)
            .await
            .map_err(|msg| {
                if models::is_subscription_quota_limited_text(&msg) {
                    LoginErrorPayload::with_action(
                        "SUBSCRIPTION_QUOTA_LIMIT",
                        msg,
                        auth::SUBSCRIPTION_INSTALLER_PATH,
                    )
                } else if models::is_quota_exhausted_text(&msg) {
                    LoginErrorPayload::with_action(
                        "INSUFFICIENT_QUOTA",
                        msg,
                        auth::WALLET_RECHARGE_PATH,
                    )
                } else {
                    LoginErrorPayload::new("GATEWAY_VERIFY_FAILED", msg)
                }
            })?;
        let site_cfg = self.fetch_and_cache_site_config().await;
        models::apply_curated_probe_models(&mut plan, &site_cfg.probe_models);

        credential::save_api_key(&auth_res.api_key)
            .map_err(|msg| LoginErrorPayload::new("OTHER", msg))?;
        credential::save_account_email(&auth_res.email);
        if let Some(nick) = auth_res.nickname.as_deref() {
            credential::save_account_nickname(nick);
        } else {
            credential::delete_account_nickname();
        }
        if !self.bundle.manifest.stub {
            if let Some(home) = dirs::home_dir() {
                orca_plugin::remove_handoff_file(&home);
            }
            Self::persist_orca_wallet_plugin_state(
                self.effective_state_dir().as_deref(),
                false,
                None,
                Some(None),
            );
            self.state.lock().unwrap().orca_wallet_plugin_status = OrcaWalletPluginUiStatus::None;
        }
        self.set_needs_recharge(false);
        self.refresh_local_inspection_with_config(&site_cfg).await;
        self.apply_model_plan_with_secret(plan, Some(&auth_res.api_key));
        self.log.record(
            format!(
                "账号 {} 已登录并加密保存凭据至系统凭据存储",
                credential::mask_email(&auth_res.email)
            ),
            Some(&auth_res.api_key),
        );
        Ok(self.snapshot())
    }

    /// 校验用户输入的 API Key，向网关查询授权模型列表并生成激活规划，通过后再安全存入系统凭据库。
    pub async fn connect_and_plan_key(&self, raw_key: &str) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请待完成后再切换账号".to_string())?;

        let validated = credential::validate_api_key(raw_key)?;
        self.check_site_install_balance(&validated).await?;
        let mut plan = models::verify_key_and_plan(&validated, &self.log).await?;
        let site_cfg = self.fetch_and_cache_site_config().await;
        models::apply_curated_probe_models(&mut plan, &site_cfg.probe_models);
        credential::delete_account_email();
        credential::delete_account_nickname();
        credential::save_api_key(&validated)?;
        if !self.bundle.manifest.stub {
            if let Some(home) = dirs::home_dir() {
                orca_plugin::remove_handoff_file(&home);
            }
            Self::persist_orca_wallet_plugin_state(
                self.effective_state_dir().as_deref(),
                false,
                None,
                Some(None),
            );
            self.state.lock().unwrap().orca_wallet_plugin_status = OrcaWalletPluginUiStatus::None;
        }
        self.set_needs_recharge(false);
        self.refresh_local_inspection_with_config(&site_cfg).await;
        self.apply_model_plan_with_secret(plan, Some(&validated));
        self.log
            .record("API Key 已通过网关鉴权并加密保存至系统凭据存储", Some(&validated));
        Ok(self.snapshot())
    }

    fn set_needs_recharge(&self, needs_recharge: bool) {
        let mut guard = self.state.lock().unwrap();
        guard.needs_recharge = needs_recharge;
        if needs_recharge {
            guard.active_plan = None;
            guard.recharge_notice = None;
            guard.recharge_action_path = Some(auth::WALLET_RECHARGE_PATH.to_owned());
        } else {
            guard.recharge_notice = None;
            guard.recharge_action_path = None;
        }
    }

    fn set_needs_recharge_with_action(&self, notice: String, action_path: Option<String>) {
        let mut guard = self.state.lock().unwrap();
        guard.needs_recharge = true;
        guard.recharge_notice = Some(notice);
        guard.recharge_action_path = auth::sanitize_installer_action_path(action_path.as_deref())
            .or_else(|| Some(auth::WALLET_RECHARGE_PATH.to_owned()));
        guard.active_plan = None;
    }

    fn set_billing_block_from_error(&self, err: &str) {
        if models::is_subscription_quota_limited_text(err) {
            self.set_needs_recharge_with_action(
                models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.to_owned(),
                Some(auth::SUBSCRIPTION_INSTALLER_PATH.to_owned()),
            );
        } else {
            self.set_needs_recharge_with_action(
                err.to_owned(),
                Some(auth::WALLET_RECHARGE_PATH.to_owned()),
            );
        }
    }

    /// 调用官网 `GET /api/installer/balance` 实时校验是否满足安装门禁（有效订阅或模型钱包达标）。
    /// 服务端返回 `eligible = true`（含纯订阅 ¥0 余额）直接放行；
    /// 明确返回 `eligible = false` 时写入 `needs_recharge = true`、服务端 `notice` 与校验后的安全 `action_path` 并返回 `Err`；
    /// 离线占位模式或旧版官网未提供该接口时静默回退网关 `/v1/models` 校验。
    async fn check_site_install_balance(&self, api_key: &str) -> Result<(), String> {
        // 离线占位模式或指向本机 Mock 网关但未配置 Mock 站点时，跳过访问线上官网，直接回退网关校验。
        if std::env::var_os("TOKEN_MATRIX_SITE_URL").is_none()
            && (self.bundle.manifest.stub || std::env::var_os("TOKEN_MATRIX_GATEWAY_URL").is_some())
        {
            return Ok(());
        }
        let site_root = auth::effective_website_root();
        self.check_site_install_balance_with_root(&site_root, api_key)
            .await
    }

    async fn check_site_install_balance_with_root(
        &self,
        site_root: &str,
        api_key: &str,
    ) -> Result<(), String> {
        match site_config::fetch_installer_balance(site_root, api_key, &self.log).await {
            site_config::InstallerBalanceCheck::Insufficient(info) => {
                let min_e4 = info.min_install_e4.max(auth::INSTALL_MIN_BALANCE_E4);
                let msg = info
                    .notice
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| auth::format_min_balance_notice(info.balance_e4, min_e4, false));
                let action_path = info
                    .safe_action_path()
                    .unwrap_or_else(|| auth::WALLET_RECHARGE_PATH.to_owned());
                self.set_needs_recharge_with_action(msg.clone(), Some(action_path.clone()));
                self.log.record(
                    format!(
                        "[余额检查] 账号暂未满足安装门槛 (balanceE4={}, minE4={min_e4}, source={}, actionPath={action_path})",
                        info.balance_e4,
                        info.eligibility_source.as_deref().unwrap_or("none")
                    ),
                    Some(api_key),
                );
                Err(msg)
            }
            site_config::InstallerBalanceCheck::Eligible(info) => {
                if info.has_active_subscription
                    || info.eligibility_source.as_deref() == Some("subscription")
                {
                    self.log.write_stage(
                        "INFO",
                        "balance.check",
                        format!(
                            "有效订阅放行安装门禁 (source={}, plan={}, balanceE4={})",
                            info.eligibility_source.as_deref().unwrap_or("subscription"),
                            info.subscription_plan_name.as_deref().unwrap_or("订阅"),
                            info.balance_e4
                        ),
                        Some(api_key),
                    );
                }
                Ok(())
            }
            site_config::InstallerBalanceCheck::Unavailable(_) => Ok(()),
        }
    }

    /// 余额或订阅状态恢复后清理此前仅因计费/配额被标记为失败的组件行，便于用户无缝继续安装或验证。
    fn clear_quota_failed_rows(&self) {
        let mut guard = self.state.lock().unwrap();
        for row in guard.rows.values_mut() {
            if row.status != StepStatus::Failed {
                continue;
            }
            let detail_is_quota = models::is_quota_or_subscription_limit_text(&row.detail);
            let probes_all_quota = !row.model_probes.is_empty()
                && row
                    .model_probes
                    .iter()
                    .filter(|p| !p.ok)
                    .all(|p| {
                        p.error
                            .as_deref()
                            .is_some_and(models::is_quota_or_subscription_limit_text)
                    });
            if detail_is_quota || probes_all_quota {
                row.status = StepStatus::Pending;
                row.detail.clear();
                row.model_probes.clear();
            }
        }
    }

    /// 充值或订阅变更切回窗口 / 手动点击复检时实时复检已登录账号门禁与模型规划。
    /// 若仍未达标返回 `Ok(snapshot)`（`needsRecharge = true`）避免前端闪报错条；
    /// 若已恢复则清除 `needsRecharge`、重置计费相关失败行并返回最新快照。
    pub async fn recheck_balance(&self) -> Result<SetupSnapshot, String> {
        let Ok(_guard) = self.gate.try_lock() else {
            return Ok(self.snapshot());
        };
        let Some(stored) = credential::load_api_key()? else {
            self.set_needs_recharge(false);
            return Ok(self.snapshot());
        };
        if self.check_site_install_balance(&stored).await.is_err() {
            return Ok(self.snapshot());
        }
        match models::verify_key_and_plan(&stored, &self.log).await {
            Ok(mut plan) => {
                let site_cfg = self.fetch_and_cache_site_config().await;
                models::apply_curated_probe_models(&mut plan, &site_cfg.probe_models);
                self.set_needs_recharge(false);
                self.clear_quota_failed_rows();
                self.refresh_local_inspection_with_config(&site_cfg).await;
                self.apply_model_plan_with_secret(plan, Some(&stored));
                Ok(self.snapshot())
            }
            Err(err) if models::is_quota_or_subscription_limit_text(&err) => {
                self.set_billing_block_from_error(&err);
                Ok(self.snapshot())
            }
            Err(err) => Err(err),
        }
    }

    /// 启动或深链接导入后后台刷新已保存密钥的模型规划（若当前离线则静默延后到点击安装时核验）。
    pub async fn refresh_stored_key_plan(&self) {
        let Ok(_guard) = self.gate.try_lock() else {
            return;
        };
        let Some(stored) = credential::load_api_key().ok().flatten() else {
            return;
        };
        let fp = credential::key_fingerprint(&stored);
        {
            let guard = self.state.lock().unwrap();
            if guard
                .active_plan
                .as_ref()
                .is_some_and(|p| p.key_fingerprint == fp)
                && !guard.needs_recharge
            {
                return;
            }
        }
        if self.check_site_install_balance(&stored).await.is_err() {
            return;
        }
        match models::verify_key_and_plan(&stored, &self.log).await {
            Ok(mut plan) => {
                let site_cfg = self.fetch_and_cache_site_config().await;
                models::apply_curated_probe_models(&mut plan, &site_cfg.probe_models);
                self.set_needs_recharge(false);
                self.clear_quota_failed_rows();
                self.refresh_local_inspection_with_config(&site_cfg).await;
                self.apply_model_plan_with_secret(plan, Some(&stored));
            }
            Err(err) if models::is_quota_or_subscription_limit_text(&err) => {
                self.set_billing_block_from_error(&err);
                self.log.record(
                    "[余额检查] 已保存账号当前受余额或订阅配额限制，等待恢复后继续",
                    Some(&stored),
                );
            }
            Err(_) => {}
        }
    }

    pub fn disconnect_key(&self) -> Result<SetupSnapshot, String> {
        let home = if !self.bundle.manifest.stub {
            dirs::home_dir()
        } else {
            None
        };
        self.disconnect_key_in_home(home.as_deref())
    }

    fn disconnect_key_in_home(&self, home: Option<&std::path::Path>) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请待完成后再退出账号".to_string())?;
        credential::delete_api_key()?;
        if let Some(home) = home {
            ccswitch::clear_cached_tm_snapshots(home);
            orca_plugin::remove_handoff_file(home);
        }
        self.log.clear_models_and_tasks();
        let (rows, installed_paths) = Self::initial_rows_and_paths(&self.bundle);
        if !self.bundle.manifest.stub && !(cfg!(test) && self.app_data_dir.is_none()) {
            Self::persist_orca_wallet_plugin_state(
                self.effective_state_dir().as_deref(),
                false,
                None,
                Some(None),
            );
        }
        {
            let mut guard = self.state.lock().unwrap();
            guard.needs_recharge = false;
            guard.recharge_notice = None;
            guard.recharge_action_path = None;
            guard.active_plan = None;
            guard.started_at = 0;
            guard.finished_at = 0;
            guard.rows = rows;
            guard.installed_paths = installed_paths;
            guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::None;
            guard.last_wallet_plugin_report = None;
            guard.current_run_report_key = None;
        }
        self.log.record("已从系统凭据存储移除当前密钥并重置激活计划", None);
        Ok(self.snapshot())
    }

    /// 提交脱敏问题反馈至 `/v1/feedback`（兼容 `server/feedback-api.md` 契约）。
    pub async fn submit_feedback(&self, req: FeedbackRequest) -> Result<FeedbackReceipt, String> {
        let snap = self.snapshot();
        let stage = if snap.running {
            FeedbackStage::Installing
        } else if snap.rows.iter().any(|r| r.status == StepStatus::Failed) || snap.has_failure {
            FeedbackStage::Failed
        } else if !snap.connected {
            FeedbackStage::Catalog
        } else if snap.rows.iter().any(|r| r.status == StepStatus::Ready)
            && snap
                .rows
                .iter()
                .all(|r| matches!(r.status, StepStatus::Ready | StepStatus::Skipped))
        {
            FeedbackStage::Ready
        } else if snap.started_at == 0 {
            FeedbackStage::Configuration
        } else {
            FeedbackStage::Failed
        };
        let elapsed_seconds = if snap.started_at > 0 {
            Some(snap.elapsed_ms / 1000)
        } else {
            None
        };
        feedback::submit_feedback(req, stage, elapsed_seconds, &self.log).await
    }

    pub fn apply_model_plan(&self, plan: ModelPlan) {
        self.apply_model_plan_with_secret(plan, None);
    }

    pub fn apply_model_plan_with_secret(&self, plan: ModelPlan, active_secret: Option<&str>) {
        struct DesktopHint {
            satisfied: bool,
            installed_version: Option<String>,
            needs_upgrade: bool,
            upgrade_reason: Option<String>,
            version: Option<String>,
            detail: String,
            path: Option<String>,
            exe: Option<PathBuf>,
        }
        let mut desktop_hints: BTreeMap<ComponentId, DesktopHint> = BTreeMap::new();
        if !self.bundle.manifest.stub {
            for id in [ComponentId::Ccswitch, ComponentId::Orca] {
                if let Some(meta) = self.bundle.manifest.components.get(&id) {
                    let floor = self.effective_desktop_floor(id);
                let hint = match desktop::inspect_installed_desktop(id, &floor) {
                    DesktopInspection::Satisfied(app) => {
                        let ver = app.raw_version.unwrap_or_else(|| meta.version.clone());
                        let dir = display_install_location(id, &app.executable);
                        DesktopHint {
                            satisfied: true,
                            installed_version: Some(ver.clone()),
                            needs_upgrade: false,
                            upgrade_reason: None,
                            version: Some(ver.clone()),
                            detail: format!("本机已安装 v{ver}，将直接使用"),
                            path: Some(dir),
                            exe: Some(app.executable),
                        }
                    }
                    DesktopInspection::NeedsUpgrade { app, reason, .. } => {
                        let detail = match app.raw_version.as_deref() {
                            Some(cur) if !cur.trim().is_empty() => {
                                format!("当前 v{cur}，需升级至 v{}", meta.version)
                            }
                            _ => format!("旧版需升级至 v{}", meta.version),
                        };
                        let dir = display_install_location(id, &app.executable);
                        DesktopHint {
                            satisfied: false,
                            installed_version: app.raw_version,
                            needs_upgrade: true,
                            upgrade_reason: Some(reason),
                            version: Some(meta.version.clone()),
                            detail,
                            path: Some(dir),
                            exe: None,
                        }
                    }
                    DesktopInspection::Missing => DesktopHint {
                        satisfied: false,
                        installed_version: None,
                        needs_upgrade: false,
                        upgrade_reason: None,
                        version: Some(meta.version.clone()),
                        detail: "待安装".into(),
                        path: None,
                        exe: None,
                    },
                };
                    desktop_hints.insert(id, hint);
                }
            }
        }

        let mut guard = self.state.lock().unwrap();
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            if let Some(hint) = desktop_hints.remove(&id) {
                if let Some(exe_path) = hint.exe {
                    guard.installed_paths.insert(id, exe_path);
                } else if !self.bundle.manifest.stub {
                    guard.installed_paths.remove(&id);
                }
                if let Some(row) = guard.rows.get_mut(&id) {
                    row.selected_model = None;
                    row.progress_percent = None;
                    row.model_probes.clear();
                    row.status = StepStatus::Pending;
                    if !self.bundle.manifest.stub {
                        row.installed = hint.satisfied;
                        row.installed_version = hint.installed_version;
                        row.needs_upgrade = hint.needs_upgrade;
                        row.upgrade_reason = hint.upgrade_reason;
                    }
                    row.version = hint.version;
                    row.detail = hint.detail;
                    if hint.path.is_some() {
                        row.install_path = hint.path;
                    }
                }
            }
        }

        for id in ComponentId::CLIS {
            let bundled_ver = self
                .bundle
                .manifest
                .components
                .get(&id)
                .map(|c| c.version.clone());
            if let (Some(row), Some(agent_plan)) = (guard.rows.get_mut(&id), plan.plan_for(id)) {
                // 已实测出本机真实可用版本时保留真实版本号，不再被目标清单版本号覆盖
                if !row.installed || row.version.is_none() {
                    row.version = bundled_ver;
                }
                if agent_plan.authorized {
                    let model = agent_plan.preferred_model.clone().unwrap_or_default();
                    row.status = StepStatus::Pending;
                    row.selected_model = Some(model);
                    if !row.needs_upgrade {
                        row.detail = format!("已开通（{} 个可用模型）", agent_plan.candidate_count);
                    }
                } else {
                    row.status = StepStatus::Skipped;
                    row.selected_model = None;
                    row.needs_upgrade = false;
                    row.upgrade_reason = None;
                    row.detail = "当前密钥未包含，已跳过".into();
                }
            }
        }

        let doctor_candidates = plan.doctor_candidates();
        let doctor_model_ref = plan.primary_doctor_model();
        let doctor_family_ref = doctor_candidates
            .first()
            .and_then(|c| c.engine.model_family())
            .or(Some("gpt"));
        for id in ComponentId::DESKTOPS {
            self.log.record_component_models(
                id.as_str(),
                doctor_family_ref,
                doctor_model_ref,
                None,
                active_secret,
            );
        }
        for id in ComponentId::CLIS {
            let client_model = plan
                .plan_for(id)
                .and_then(|p| p.preferred_model.as_deref());
            self.log.record_component_models(
                id.as_str(),
                id.model_family(),
                doctor_model_ref,
                client_model,
                active_secret,
            );
        }

        guard.active_plan = Some(plan);
    }

    fn update_row(&self, id: ComponentId, status: StepStatus, detail: impl Into<String>) {
        let mut guard = self.state.lock().unwrap();
        if let Some(row) = guard.rows.get_mut(&id) {
            row.status = status;
            if status != StepStatus::Downloading {
                row.progress_percent = None;
            }
            if status == StepStatus::Ready {
                row.installed = true;
                row.needs_upgrade = false;
                row.upgrade_reason = None;
                if row.installed_version.is_none() {
                    row.installed_version = row.version.clone();
                }
            }
            row.detail = detail.into();
        }
    }

    fn update_row_probes(&self, id: ComponentId, probes: Vec<ModelProbeResult>) {
        let mut guard = self.state.lock().unwrap();
        if let Some(row) = guard.rows.get_mut(&id) {
            row.model_probes = probes;
        }
    }

    fn make_progress_cb(&self, id: ComponentId) -> impl Fn(DownloadProgress) + Send + Sync + 'static {
        let state = Arc::clone(&self.state);
        move |p: DownloadProgress| {
            let mut guard = state.lock().unwrap();
            if let Some(row) = guard.rows.get_mut(&id) {
                row.status = StepStatus::Downloading;
                let pct = if p.total_bytes > 0 {
                    Some(((p.downloaded_bytes.saturating_mul(100)) / p.total_bytes).min(100) as u8)
                } else {
                    None
                };
                row.progress_percent = pct;
                row.detail = match p.phase {
                    "decompressing" => "解压中...".into(),
                    "verifying" => "校验安装包...".into(),
                    _ => {
                        let done_mb = p.downloaded_bytes as f64 / (1024.0 * 1024.0);
                        let speed_mb = p.speed_bps as f64 / (1024.0 * 1024.0);
                        if p.total_bytes > 0 {
                            let total_mb = p.total_bytes as f64 / (1024.0 * 1024.0);
                            format!("下载中 {done_mb:.1} / {total_mb:.1} MB · {speed_mb:.1} MB/s")
                        } else {
                            format!("下载中 {done_mb:.1} MB · {speed_mb:.1} MB/s")
                        }
                    }
                };
            }
        }
    }

    fn update_row_with_version(
        &self,
        id: ComponentId,
        status: StepStatus,
        version: Option<String>,
        detail: impl Into<String>,
    ) {
        let mut guard = self.state.lock().unwrap();
        if let Some(row) = guard.rows.get_mut(&id) {
            row.status = status;
            row.progress_percent = None;
            if let Some(ver) = version {
                row.version = Some(ver.clone());
                if status == StepStatus::Ready || status == StepStatus::Installing {
                    row.installed_version = Some(ver);
                }
            }
            if status == StepStatus::Ready {
                row.installed = true;
                row.needs_upgrade = false;
                row.upgrade_reason = None;
            }
            row.detail = detail.into();
        }
    }

    fn record_path(&self, id: ComponentId, path: PathBuf) {
        let display = display_install_location(id, &path);
        let mut guard = self.state.lock().unwrap();
        guard.installed_paths.insert(id, path);
        if let Some(row) = guard.rows.get_mut(&id) {
            row.install_path = Some(display);
        }
    }

    /// 启动已核验的桌面应用（Orca / CC Switch），并注入包含新装 CLI 目录的最新完整 `PATH`，
    /// 确保无需重启资源管理器或系统即可在 Orca 中立即发现并调用所有已安装的编程 Agent。
    pub fn open_desktop_app(&self, id: ComponentId) -> Result<(), String> {
        let (path, extra_cli_dirs) = {
            let guard = self.state.lock().unwrap();
            let resolved = guard
                .installed_paths
                .get(&id)
                .cloned()
                .filter(|p| p.is_file())
                .or_else(|| desktop::detect_installed_desktop(id))
                .ok_or_else(|| format!("尚未在本机检测到已安装的 {}", id.title()))?;

            let mut cli_dirs = Vec::new();
            for cli_id in ComponentId::CLIS {
                if let Some(cli_bin) = guard.installed_paths.get(&cli_id) {
                    if let Some(parent) = cli_bin.parent() {
                        cli_dirs.push(parent.to_path_buf());
                    }
                }
            }
            (resolved, cli_dirs)
        };

        let bin_dir = preflight::managed_bin_dir()?;
        let fresh_path = env::build_desktop_launch_path(&bin_dir, &extra_cli_dirs)?;

        let mut launched = false;
        #[cfg(target_os = "macos")]
        {
            if let Some(app_bundle) = path
                .ancestors()
                .find(|p| p.extension().is_some_and(|ext| ext == "app"))
            {
                let mut open_cmd = std::process::Command::new("/usr/bin/open");
                if let Some(path_str) = fresh_path.to_str() {
                    open_cmd.arg("--env").arg(format!("PATH={path_str}"));
                }
                open_cmd
                    .arg("-a")
                    .arg(app_bundle)
                    .spawn()
                    .map_err(|e| format!("启动 {} 失败: {e}", id.title()))?;
                launched = true;
            }
        }

        if !launched {
            let mut cmd = std::process::Command::new(&path);
            cmd.env("PATH", &fresh_path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(home) = dirs::home_dir() {
                cmd.current_dir(home);
            }
            cmd.spawn()
                .map_err(|e| format!("启动 {} 失败: {e}", id.title()))?;
        }

        if id == ComponentId::Orca {
            let (persisted_pending, _) = self.load_persisted_wallet_plugin_pending();
            let should_highlight_activating = {
                let mut guard = self.state.lock().unwrap();
                let was_pending = guard.orca_wallet_plugin_status
                    == OrcaWalletPluginUiStatus::Pending
                    || guard.orca_wallet_plugin_status == OrcaWalletPluginUiStatus::Activating
                    || persisted_pending;
                if was_pending {
                    guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Activating;
                }
                was_pending
            };
            if let (Some(home), Some(api_key)) = (
                dirs::home_dir(),
                credential::load_api_key().ok().flatten(),
            ) {
                if should_highlight_activating {
                    self.orca_plugin_activating_now
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let site_root = auth::effective_website_root();
                let orca_floor = self.effective_desktop_floor(ComponentId::Orca);
                let orca_ver = match desktop::inspect_installed_desktop(ComponentId::Orca, &orca_floor)
                {
                    DesktopInspection::Satisfied(app)
                    | DesktopInspection::NeedsUpgrade { app, .. } => {
                        app.version.map(|v| v.to_string()).or(app.raw_version)
                    }
                    DesktopInspection::Missing => None,
                };
                self.arm_orca_wallet_plugin_watcher(
                    home,
                    Some(path),
                    orca_ver,
                    site_root,
                    api_key,
                    true,
                    true,
                    should_highlight_activating,
                );
            }
        }
        Ok(())
    }

    async fn setup_orca_wallet_plugin_and_watch(
        &self,
        home: &std::path::Path,
        installed_orca_exe: Option<&std::path::Path>,
        installed_orca_version: Option<&str>,
        api_key: &str,
        is_deferred_reconcile: bool,
    ) -> orca_plugin::OrcaWalletPluginSetupResult {
        let site_root = auth::effective_website_root();
        let options = orca_plugin::OrcaWalletPluginSetupOptions {
            installed_orca_version,
            bundle_mode: self.bundle.manifest.mode,
            allow_remote_fetch: true,
        };
        let result = orca_plugin::setup_orca_wallet_plugin_detailed(
            home,
            installed_orca_exe,
            &site_root,
            api_key,
            options,
            &self.log,
        )
        .await;

        let state_dir = if cfg!(test) && self.app_data_dir.is_none() {
            None
        } else {
            self.effective_state_dir()
        };

        let (run_report_key, prev_ui_status) = {
            let mut guard = self.state.lock().unwrap();
            let prev = guard.orca_wallet_plugin_status;
            guard.last_wallet_plugin_report = Some(result.report.clone());
            match result.outcome {
                orca_plugin::OrcaWalletPluginOutcome::HostNotReady => {
                    guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Pending;
                }
                orca_plugin::OrcaWalletPluginOutcome::Installed => {
                    guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Ready;
                }
                orca_plugin::OrcaWalletPluginOutcome::AlreadyReady => {
                    guard.orca_wallet_plugin_status = if matches!(
                        prev,
                        OrcaWalletPluginUiStatus::Pending | OrcaWalletPluginUiStatus::Activating
                    ) {
                        OrcaWalletPluginUiStatus::Ready
                    } else {
                        OrcaWalletPluginUiStatus::None
                    };
                }
                orca_plugin::OrcaWalletPluginOutcome::Skipped => {
                    if !is_deferred_reconcile {
                        guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::None;
                    }
                }
            }
            (guard.current_run_report_key.clone(), prev)
        };

        match result.outcome {
            orca_plugin::OrcaWalletPluginOutcome::HostNotReady => {
                let persisted_key_update = if !is_deferred_reconcile {
                    Some(run_report_key.as_deref())
                } else {
                    None
                };
                Self::persist_orca_wallet_plugin_state(
                    state_dir.as_deref(),
                    true,
                    result.report.version.as_deref(),
                    persisted_key_update,
                );
                // 主流程已预落盘验证后的 current/ 目录，后台 watcher 轮询期间不再重复请求远端 /latest
                self.arm_orca_wallet_plugin_watcher(
                    home.to_path_buf(),
                    installed_orca_exe.map(std::path::Path::to_path_buf),
                    installed_orca_version.map(str::to_owned),
                    site_root,
                    zeroize::Zeroizing::new(api_key.to_owned()),
                    false,
                    false,
                    true,
                );
            }
            orca_plugin::OrcaWalletPluginOutcome::Installed
            | orca_plugin::OrcaWalletPluginOutcome::AlreadyReady => {
                let (_, saved_report_key) = self.load_persisted_wallet_plugin_pending();
                Self::persist_orca_wallet_plugin_state(
                    state_dir.as_deref(),
                    false,
                    result.report.version.as_deref(),
                    Some(None),
                );
                // 若是后续启动/延迟自愈完成，按原装机 reportKey 回传最终插件覆盖状态
                if is_deferred_reconcile
                    || matches!(
                        prev_ui_status,
                        OrcaWalletPluginUiStatus::Pending | OrcaWalletPluginUiStatus::Activating
                    )
                {
                    if let Some(rk) = saved_report_key.or(run_report_key) {
                        if !(self.bundle.manifest.stub
                            && std::env::var_os("TOKEN_MATRIX_SITE_URL").is_none())
                        {
                            let mut deferred_report = result.report.clone();
                            deferred_report.deferred = true;
                            let update_payload = WalletPluginStatusUpdatePayload {
                                report_key: rk,
                                app_version: env!("CARGO_PKG_VERSION").to_owned(),
                                wallet_plugin: deferred_report,
                            };
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                site_config::submit_wallet_plugin_status_update(
                                    &site_root,
                                    api_key,
                                    &update_payload,
                                ),
                            )
                            .await;
                        }
                    }
                }
            }
            orca_plugin::OrcaWalletPluginOutcome::Skipped => {}
        }

        result
    }

    /// 当安装或升级结束时 Orca 尚未打开，或者用户刚点击「打开 Orca」时，在后台轻量监听 Orca 宿主就绪后
    /// 自动静默完成钱包插件安装与审批（全局单飞原子锁 + `watch` 0ms 瞬时唤醒 + 关窗隐身收尾保护）。
    #[allow(clippy::too_many_arguments)]
    fn arm_orca_wallet_plugin_watcher(
        &self,
        home: PathBuf,
        orca_exe: Option<PathBuf>,
        installed_orca_version: Option<String>,
        site_root: String,
        api_key: zeroize::Zeroizing<String>,
        launched_now: bool,
        allow_remote_fetch_once: bool,
        track_ui_activation: bool,
    ) {
        use std::sync::atomic::Ordering;
        if cfg!(test)
            || self.bundle.manifest.stub
            || std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some()
        {
            if !self.orca_plugin_watch_active.load(Ordering::SeqCst) {
                self.orca_plugin_activating_now.store(false, Ordering::SeqCst);
            }
            return;
        }
        if self
            .orca_plugin_watch_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // 已有后台监听任务正在 2s 轮询睡眠中：用户点击「打开 Orca」时立即 0ms 唤醒，消除轮询空窗
            if launched_now {
                self.orca_plugin_launch_tx.send_modify(|n| *n = n.wrapping_add(1));
            }
            return;
        }

        let active_flag = Arc::clone(&self.orca_plugin_watch_active);
        let activating_flag = Arc::clone(&self.orca_plugin_activating_now);
        let finish_notify = Arc::clone(&self.orca_plugin_finish_notify);
        let mut launch_rx = self.orca_plugin_launch_tx.subscribe();
        let state_arc = Arc::clone(&self.state);
        let state_dir = self.effective_state_dir();
        let log = self.log.clone();
        let bundle_mode = self.bundle.manifest.mode;
        let stub_bundle = self.bundle.manifest.stub;

        tauri::async_runtime::spawn(async move {
            struct ClearOnDrop {
                active: Arc<std::sync::atomic::AtomicBool>,
                activating: Arc<std::sync::atomic::AtomicBool>,
                finish_notify: Arc<tokio::sync::Notify>,
            }
            impl Drop for ClearOnDrop {
                fn drop(&mut self) {
                    self.activating.store(false, Ordering::SeqCst);
                    self.active.store(false, Ordering::SeqCst);
                    self.finish_notify.notify_waiters();
                }
            }
            let _guard = ClearOnDrop {
                active: active_flag,
                activating: Arc::clone(&activating_flag),
                finish_notify,
            };

            let mut launched_or_detected = launched_now;
            if !launched_or_detected {
                // 等待用户从任意入口（桌面快捷方式/开始菜单/安装助手「打开 Orca」按钮）打开 Orca，最多守候 5 分钟
                let initial_seq = *launch_rx.borrow();
                for _ in 0..150 {
                    if desktop::is_desktop_process_running(ComponentId::Orca) {
                        launched_or_detected = true;
                        break;
                    }
                    tokio::select! {
                        changed = launch_rx.changed() => {
                            if changed.is_ok() && *launch_rx.borrow() != initial_seq {
                                launched_or_detected = true;
                                break;
                            }
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                    }
                }
                if !launched_or_detected {
                    return;
                }
            }

            if track_ui_activation {
                activating_flag.store(true, Ordering::SeqCst);
                let mut guard = state_arc.lock().unwrap();
                if matches!(
                    guard.orca_wallet_plugin_status,
                    OrcaWalletPluginUiStatus::Pending | OrcaWalletPluginUiStatus::Activating
                ) {
                    guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Activating;
                }
            }

            // Orca 刚拉起后给 Electron 主进程与本地 IPC 套接字预热 1.5 秒，随后最多重试 12 次（~25s）
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let mut final_result: Option<orca_plugin::OrcaWalletPluginSetupResult> = None;
            for attempt in 0..12 {
                let options = orca_plugin::OrcaWalletPluginSetupOptions {
                    installed_orca_version: installed_orca_version.as_deref(),
                    bundle_mode,
                    allow_remote_fetch: allow_remote_fetch_once && attempt == 0,
                };
                let res = orca_plugin::setup_orca_wallet_plugin_detailed(
                    &home,
                    orca_exe.as_deref(),
                    &site_root,
                    &api_key,
                    options,
                    &log,
                )
                .await;
                if res.outcome != orca_plugin::OrcaWalletPluginOutcome::HostNotReady {
                    final_result = Some(res);
                    break;
                }
                if attempt < 11 {
                    tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
                }
            }

            if let Some(res) = final_result {
                match res.outcome {
                    orca_plugin::OrcaWalletPluginOutcome::Installed
                    | orca_plugin::OrcaWalletPluginOutcome::AlreadyReady => {
                        let report_key = {
                            let mut guard = state_arc.lock().unwrap();
                            let prev = guard.orca_wallet_plugin_status;
                            guard.last_wallet_plugin_report = Some(res.report.clone());
                            if matches!(
                                prev,
                                OrcaWalletPluginUiStatus::Pending
                                    | OrcaWalletPluginUiStatus::Activating
                            ) || res.outcome == orca_plugin::OrcaWalletPluginOutcome::Installed
                            {
                                guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Ready;
                            }
                            guard.current_run_report_key.clone()
                        };
                        let persisted_key = state_dir
                            .as_deref()
                            .and_then(state::load_state)
                            .and_then(|st| st.last_install_report_key);
                        Self::persist_orca_wallet_plugin_state(
                            state_dir.as_deref(),
                            false,
                            res.report.version.as_deref(),
                            Some(None),
                        );

                        if let Some(rk) = persisted_key.or(report_key) {
                            if !(stub_bundle && std::env::var_os("TOKEN_MATRIX_SITE_URL").is_none())
                            {
                                let mut deferred_report = res.report.clone();
                                deferred_report.deferred = true;
                                let payload = WalletPluginStatusUpdatePayload {
                                    report_key: rk,
                                    app_version: env!("CARGO_PKG_VERSION").to_owned(),
                                    wallet_plugin: deferred_report,
                                };
                                match tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    site_config::submit_wallet_plugin_status_update(
                                        &site_root, &api_key, &payload,
                                    ),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {
                                        log.write_stage(
                                            "INFO",
                                            "orca.plugin",
                                            "已向后台回传 Orca 钱包插件延迟激活状态",
                                            Some(&api_key),
                                        );
                                    }
                                    Ok(Err(err)) => {
                                        log.write_stage(
                                            "INFO",
                                            "orca.plugin",
                                            format!("回传 Orca 钱包插件延迟激活状态跳过: {err}"),
                                            Some(&api_key),
                                        );
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }
                    orca_plugin::OrcaWalletPluginOutcome::Skipped
                    | orca_plugin::OrcaWalletPluginOutcome::HostNotReady => {
                        let mut guard = state_arc.lock().unwrap();
                        if guard.orca_wallet_plugin_status == OrcaWalletPluginUiStatus::Activating {
                            guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Pending;
                        }
                    }
                }
            } else {
                // 全部重试窗口结束仍未等到 Orca 就绪：回退为 Pending，下次打开再续接
                let mut guard = state_arc.lock().unwrap();
                if guard.orca_wallet_plugin_status == OrcaWalletPluginUiStatus::Activating {
                    guard.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::Pending;
                }
            }
        });
    }

    pub fn restore_original_configs(&self) -> Result<SetupSnapshot, String> {
        {
            let s = self.state.lock().unwrap();
            if s.running {
                return Err("安装正在进行中，无法在此时恢复原配置".into());
            }
        }
        let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
        let count = ccswitch::restore_original_configs(&home)?;
        self.record_lifecycle_state(ManagedLifecycle::RestoredByUser, None, None, None, false);
        self.log.record(
            format!("已恢复客户端原始配置备份并切回原有 CC Switch 供应商（共还原 {count} 项）"),
            None,
        );
        Ok(self.snapshot())
    }

    /// 按目标供应商 ID（或自动在 Token Matrix 与原配置间）切换指定 CLI 的生效配置，并同步 CC Switch 数据库。
    pub async fn switch_cli_config(
        &self,
        id: ComponentId,
        provider_id: Option<String>,
    ) -> Result<SetupSnapshot, String> {
        if !id.is_cli() {
            return Err("仅支持切换命令行工具的配置".into());
        }
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "当前有其他安装或操作正在执行，请待完成后再切换配置".to_string())?;
        {
            let s = self.state.lock().unwrap();
            if s.running {
                return Err("安装正在进行中，请待完成后再切换配置".into());
            }
        }

        if self.bundle.manifest.stub {
            let mut guard = self.state.lock().unwrap();
            if let Some(row) = guard.rows.get_mut(&id) {
                if let Some(pid) = provider_id.as_deref().filter(|s| !s.trim().is_empty()) {
                    if let Some(found) = row.providers.iter().find(|p| p.id == pid).cloned() {
                        for p in &mut row.providers {
                            p.is_current = p.id == pid;
                        }
                        row.active_provider_id = Some(found.id);
                        row.active_provider_name = Some(found.name);
                        row.config_mode = Some(if found.is_token_matrix {
                            ccswitch::CliConfigMode::TokenMatrix
                        } else if found.is_original {
                            ccswitch::CliConfigMode::Original
                        } else {
                            ccswitch::CliConfigMode::External
                        });
                    }
                } else {
                    if !row.has_original_config {
                        return Err(format!("未检测到 {} 安装前的原有配置备份", id.title()));
                    }
                    let next = match row.config_mode {
                        Some(ccswitch::CliConfigMode::Original) => {
                            ccswitch::CliConfigMode::TokenMatrix
                        }
                        _ => ccswitch::CliConfigMode::Original,
                    };
                    row.config_mode = Some(next);
                }
            }
            drop(guard);
            return Ok(self.snapshot());
        }

        let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
        let key_opt = credential::load_api_key().ok().flatten();
        let selection_opt = {
            let guard = self.state.lock().unwrap();
            let site_cfg = guard.site_config.as_ref();
            guard
                .active_plan
                .as_ref()
                .map(|p| p.to_agent_selection_with_site(site_cfg))
        };
        let key_str = key_opt.as_deref().map(String::as_str);
        // 仅当本次会话已有真实 active_plan 时才构造 fallback_seed；
        // 冷启动（active_plan == None）切回 Token Matrix 时必须传 None，
        // 让 switch_cli_provider_with_state 优先从 cc-switch.db / .tm 快照无损恢复最新多档配置，
        // 绝不可用硬编码 AgentSelection::default() 覆写降级用户配置。
        let seed_ref = key_str.zip(selection_opt.as_ref());

        // 若 CC Switch 正在非代理模式运行，温和关闭以确保 SQLite 事务不锁库且重开后即时反映新配置
        let mut ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        if ccswitch_running && !ccswitch::inspect_proxy_managed_state(&home).is_active_or_residual()
        {
            if desktop::stop_desktop_process_gracefully(ComponentId::Ccswitch).await {
                ccswitch_running = false;
            }
        }

        let outcome = ccswitch::switch_cli_provider_with_state(
            &home,
            id,
            provider_id.as_deref(),
            seed_ref,
            ccswitch_running,
        )?;
        let msg = format!("已将 {} 切换为「{}」", id.title(), outcome.provider_name);
        self.log.record(msg, key_str);
        Ok(self.snapshot())
    }

    pub async fn run_full_install(&self) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请勿重复启动".to_string())?;

        let api_key = credential::load_api_key()?
            .ok_or_else(|| "请先登录 Token Matrix 账号".to_string())?;

        let run_report_key = site_config::generate_report_uuid();
        self.log.clear_run_tasks();
        {
            let mut s = self.state.lock().unwrap();
            s.running = true;
            s.started_at = now_ms();
            s.finished_at = 0;
            s.telemetry.clear();
            s.legacy_migration = None;
            s.orca_wallet_plugin_status = OrcaWalletPluginUiStatus::None;
            s.last_wallet_plugin_report = None;
            s.current_run_report_key = Some(run_report_key);
            for row in s.rows.values_mut() {
                row.model_probes.clear();
            }
        }

        let result = self.execute_pipeline(&api_key).await;
        let precheck_quota_abort = result.as_ref().err().is_some_and(|e| {
            models::is_quota_or_subscription_limit_text(e)
                || self.state.lock().unwrap().needs_recharge
        });

        {
            let mut s = self.state.lock().unwrap();
            s.running = false;
            if precheck_quota_abort
                && !s
                    .rows
                    .values()
                    .any(|r| r.installed || r.status == StepStatus::Ready || r.status == StepStatus::Failed)
            {
                s.started_at = 0;
                s.finished_at = 0;
            } else {
                s.finished_at = now_ms();
            }
        }

        if let Err(err) = &result {
            self.log.record(format!("[中止] {err}"), Some(&api_key));
            if !precheck_quota_abort && self.log.last_task().is_none() {
                self.log.record_task_summary(
                    DoctorTaskRecord {
                        component: "installer".into(),
                        stage: "pipeline".into(),
                        deterministic_error: err.clone(),
                        doctor_triggered: false,
                        doctor_engine: None,
                        engine_source: None,
                        trigger_code: None,
                        post_verify_passed: None,
                        doctor_model: self
                            .state
                            .lock()
                            .unwrap()
                            .active_plan
                            .as_ref()
                            .and_then(|p| p.primary_doctor_model().map(str::to_owned)),
                        outcome: "pipeline_failed".into(),
                        rounds: 0,
                        exit_code: None,
                        elapsed_ms: 0,
                        summary: err.clone(),
                    },
                    Some(&api_key),
                );
            }
        }

        if result.is_ok() && !self.bundle.manifest.stub {
            let auth_agents = {
                let guard = self.state.lock().unwrap();
                guard
                    .active_plan
                    .as_ref()
                    .map(|p| p.authorized_agents())
                    .unwrap_or_default()
            };
            self.record_lifecycle_state(
                ManagedLifecycle::Active,
                Some(CURRENT_CONFIG_REVISION),
                Some(auth_agents),
                Some(credential::key_fingerprint(&api_key)),
                false,
            );
        }

        let snap = self.snapshot();
        let quota_only_failure = precheck_quota_abort
            || (snap.needs_recharge && {
                let failed: Vec<&ComponentRow> = snap
                    .rows
                    .iter()
                    .filter(|r| r.status == StepStatus::Failed)
                    .collect();
                !failed.is_empty()
                    && failed
                        .iter()
                        .all(|r| models::is_quota_or_subscription_limit_text(&r.detail))
            });
        if !quota_only_failure {
            self.dispatch_auto_install_report(
                &api_key,
                &snap,
                result.as_ref().err().map(String::as_str),
            )
            .await;
        }

        result?;
        Ok(snap)
    }

    /// 构造提交至 `POST /api/installer/reports` 的结构化量化报告。
    fn build_quantitative_report(
        &self,
        api_key: &str,
        snap: &SetupSnapshot,
        pipeline_err: Option<&str>,
        force_ai_fallback: bool,
        override_elapsed_ms: Option<u64>,
        override_outcome: Option<&str>,
        override_summary: Option<String>,
    ) -> InstallReportPayload {
        let tasks = self.log.run_tasks_snapshot();
        let failed_rows: Vec<&ComponentRow> = snap
            .rows
            .iter()
            .filter(|r| r.status == StepStatus::Failed)
            .collect();
        let has_failure = pipeline_err.is_some() || !failed_rows.is_empty();
        let outcome = override_outcome
            .map(str::to_owned)
            .unwrap_or_else(|| if has_failure { "failed" } else { "success" }.to_owned());

        let ai_triggered_tasks: Vec<&DoctorTaskRecord> =
            tasks.iter().filter(|t| t.doctor_triggered).collect();
        let ai_fallback = force_ai_fallback || !ai_triggered_tasks.is_empty();
        let ai_fallback_count = ai_triggered_tasks.len().max(usize::from(force_ai_fallback));
        let ai_fallback_healed = if ai_triggered_tasks.is_empty() {
            force_ai_fallback && outcome == "success"
        } else {
            ai_triggered_tasks.iter().any(|t| t.outcome == "healed")
        };

        let (telemetry_map, legacy_migration, wallet_plugin_report, current_run_report_key) = {
            let guard = self.state.lock().unwrap();
            (
                guard.telemetry.clone(),
                guard.legacy_migration.clone(),
                guard.last_wallet_plugin_report.clone(),
                guard.current_run_report_key.clone(),
            )
        };

        let components: Vec<InstallReportComponent> = snap
            .rows
            .iter()
            .map(|r| {
                let t = telemetry_map.get(&r.id);
                InstallReportComponent {
                    id: r.id.as_str().to_owned(),
                    title: r.title.to_owned(),
                    kind: r.kind.to_owned(),
                    status: step_status_str(r.status).to_owned(),
                    version: r.version.clone(),
                    selected_model: r.selected_model.clone(),
                    detail: r.detail.clone(),
                    install_action: t.and_then(|x| x.install_action.clone()),
                    install_method: t.and_then(|x| x.install_method.clone()),
                    resolved_path: t.and_then(|x| x.resolved_path.clone()),
                    elapsed_ms: t.and_then(|x| x.elapsed_ms),
                    gates: t.map(|x| x.gates.clone()).unwrap_or_default(),
                    model_probes: r.model_probes.clone(),
                }
            })
            .collect();

        let primary_failure_code = components
            .iter()
            .flat_map(|c| c.gates.iter())
            .find_map(|g| {
                if !g.ok || g.healed_by_ai == Some(true) {
                    g.code.clone()
                } else {
                    None
                }
            })
            .or_else(|| tasks.iter().find_map(|t| t.trigger_code.clone()));

        let ai_tasks: Vec<InstallReportAiTask> = tasks
            .iter()
            .map(|t| InstallReportAiTask {
                component: t.component.clone(),
                stage: t.stage.clone(),
                engine: t.doctor_engine.clone(),
                engine_source: t.engine_source.clone(),
                trigger_code: t.trigger_code.clone(),
                post_verify_passed: t.post_verify_passed,
                model: t.doctor_model.clone(),
                triggered: t.doctor_triggered,
                outcome: t.outcome.clone(),
                rounds: t.rounds,
                elapsed_ms: t.elapsed_ms,
                error: if t.deterministic_error.trim().is_empty() {
                    None
                } else {
                    Some(t.deterministic_error.clone())
                },
                summary: t.summary.clone(),
            })
            .collect();

        let error_message = if outcome == "failed" {
            pipeline_err.map(str::to_owned).or_else(|| {
                let joined = failed_rows
                    .iter()
                    .map(|r| format!("{}({})", r.title, r.detail))
                    .collect::<Vec<_>>()
                    .join("; ");
                if joined.is_empty() {
                    tasks
                        .last()
                        .map(|t| t.deterministic_error.clone())
                        .filter(|s| !s.is_empty())
                } else {
                    Some(joined)
                }
            })
        } else {
            None
        };

        let summary = override_summary.unwrap_or_else(|| {
            if outcome == "success" {
                if ai_fallback {
                    "安装完成（含 AI 兜底修复）".into()
                } else {
                    "安装与模型验收全部完成".into()
                }
            } else {
                error_message
                    .clone()
                    .unwrap_or_else(|| "安装未完成".into())
            }
        });

        let trigger_mode = if force_ai_fallback {
            "manual_ai_repair"
        } else {
            "auto_install"
        }
        .to_owned();

        let report_key = if force_ai_fallback {
            site_config::generate_report_uuid()
        } else {
            current_run_report_key.unwrap_or_else(site_config::generate_report_uuid)
        };
        let wallet_plugin = if force_ai_fallback {
            None
        } else {
            wallet_plugin_report
        };

        InstallReportPayload {
            report_key,
            app_version: snap.app_version.clone(),
            outcome,
            ai_fallback,
            ai_fallback_count,
            ai_fallback_healed,
            elapsed_ms: override_elapsed_ms.unwrap_or(snap.elapsed_ms),
            trigger_mode,
            primary_failure_code,
            legacy_migration,
            wallet_plugin,
            device: InstallReportDevice {
                os: std::env::consts::OS.to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
                os_version: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                target: snap.target.clone(),
                install_orca: true,
                schema_version: 2,
            },
            components,
            ai_tasks,
            summary,
            error_message,
            logs: self.log.report_logs(Some(api_key)),
        }
    }

    fn build_auto_install_report(
        &self,
        snap: &SetupSnapshot,
        pipeline_err: Option<&str>,
    ) -> (FeedbackRequest, FeedbackStage, Option<u64>) {
        let failed_rows: Vec<&ComponentRow> = snap
            .rows
            .iter()
            .filter(|r| r.status == StepStatus::Failed)
            .collect();
        let has_failure = pipeline_err.is_some() || !failed_rows.is_empty();

        let status_summary = snap
            .rows
            .iter()
            .map(|r| {
                let st = match r.status {
                    StepStatus::Ready => "ready",
                    StepStatus::Skipped => "skipped",
                    StepStatus::Failed => "failed",
                    StepStatus::Pending => "pending",
                    StepStatus::Downloading => "downloading",
                    StepStatus::Installing => "installing",
                    StepStatus::Verifying => "verifying",
                    StepStatus::Healing => "healing",
                };
                format!("{}={st}", r.id.as_str())
            })
            .collect::<Vec<_>>()
            .join(", ");

        let elapsed_seconds = if snap.started_at > 0 {
            Some(snap.elapsed_ms / 1000)
        } else {
            None
        };

        if !has_failure {
            let req = FeedbackRequest {
                platform: None,
                categories: Vec::new(),
                description: format!("[自动上报:安装成功] 全部完成 | {status_summary}"),
                images: Vec::new(),
                api_key_override: None,
            };
            return (req, FeedbackStage::Ready, elapsed_seconds);
        }

        let platform = failed_rows.first().map(|r| r.id.as_str().to_owned());
        let last_task = self.log.last_task();
        let mut categories = Vec::new();
        let combined_err = format!(
            "{} {}",
            pipeline_err.unwrap_or_default(),
            last_task
                .as_ref()
                .map(|t| t.deterministic_error.as_str())
                .unwrap_or_default()
        )
        .to_ascii_lowercase();

        if let Some(task) = &last_task {
            match task.stage.as_str() {
                "verify_probe" => categories.push("客户端连接".to_owned()),
                "download" | "install_cli" | "install_desktop" | "upgrade_desktop" | "seed_config" => {
                    categories.push("下载与安装".to_owned())
                }
                _ => {}
            }
        }
        if combined_err.contains("401")
            || combined_err.contains("403")
            || combined_err.contains("unauthorized")
            || combined_err.contains("登录")
            || combined_err.contains("权限")
        {
            if !categories.iter().any(|c| c == "密钥与权限") {
                categories.push("密钥与权限".to_owned());
            }
        }
        if categories.is_empty() {
            categories.push(if !failed_rows.is_empty() {
                "下载与安装".to_owned()
            } else {
                "其他".to_owned()
            });
        }

        let fail_brief = if !failed_rows.is_empty() {
            failed_rows
                .iter()
                .map(|r| {
                    if r.detail.trim().is_empty() {
                        r.title.to_owned()
                    } else {
                        format!("{}({})", r.title, r.detail.trim())
                    }
                })
                .collect::<Vec<_>>()
                .join("; ")
        } else {
            pipeline_err.unwrap_or("安装中止").to_owned()
        };

        let mut description = format!("[自动上报:安装失败] {fail_brief} | {status_summary}");
        if description.chars().count() > 980 {
            description = description.chars().take(980).collect();
        }

        let req = FeedbackRequest {
            platform,
            categories,
            description,
            images: Vec::new(),
            api_key_override: None,
        };
        (req, FeedbackStage::Failed, elapsed_seconds)
    }

    async fn dispatch_auto_install_report(
        &self,
        api_key: &str,
        snap: &SetupSnapshot,
        pipeline_err: Option<&str>,
    ) {
        let quant_payload =
            self.build_quantitative_report(api_key, snap, pipeline_err, false, None, None, None);

        if !(self.bundle.manifest.stub && std::env::var_os("TOKEN_MATRIX_SITE_URL").is_none()) {
            let site_root = auth::effective_website_root();
            let secret_q = api_key.to_owned();
            let log_q = self.log.clone();
            let await_for_autorun = std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some();
            let send_quant = async move {
                match site_config::submit_install_report(&site_root, &secret_q, &quant_payload)
                    .await
                {
                    Ok(id) => {
                        log_q.write_stage(
                            "INFO",
                            "report.auto",
                            format!("结构化安装报告上报成功 (id={id})"),
                            Some(&secret_q),
                        );
                    }
                    Err(err) => {
                        log_q.write_stage(
                            "WARN",
                            "report.auto",
                            format!("结构化安装报告未送达（不影响安装结果）: {err}"),
                            Some(&secret_q),
                        );
                    }
                }
            };
            if await_for_autorun {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), send_quant).await;
            } else {
                tokio::spawn(send_quant);
            }
        }

        if self.bundle.manifest.stub && std::env::var_os("TOKEN_MATRIX_GATEWAY_URL").is_none() {
            return;
        }
        let (mut req, stage, elapsed_seconds) = self.build_auto_install_report(snap, pipeline_err);
        req.api_key_override = Some(api_key.to_owned());
        let log = self.log.clone();
        let secret = api_key.to_owned();
        let await_feedback_for_autorun = std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some();
        let send_feedback = async move {
            match feedback::submit_feedback(req, stage, elapsed_seconds, &log).await {
                Ok(receipt) => {
                    log.write_stage(
                        "INFO",
                        "feedback.auto",
                        format!("自动上报安装结果成功 (stage={stage:?}, id={})", receipt.id),
                        Some(&secret),
                    );
                }
                Err(err) => {
                    log.write_stage(
                        "WARN",
                        "feedback.auto",
                        format!("自动上报安装结果未送达（不影响安装结果）: {err}"),
                        Some(&secret),
                    );
                }
            }
        };
        if await_feedback_for_autorun {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), send_feedback).await;
        } else {
            tokio::spawn(send_feedback);
        }
    }

    /// 安装后常驻「AI 修复」入口：
    /// 拉取最新服务端 SKILL -> 解码截图附件 -> 优先调度其他健康 CLI -> 执行组件对应的确定性验收
    /// -> 绝不调用一次性探针补贴窗口（正常计费防滥用）-> 上报量化报告。
    pub async fn run_ai_repair(&self, req: AiRepairRequest) -> Result<AiRepairResult, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "当前正在执行安装或卸载操作，请待完成后再使用 AI 修复".to_string())?;

        let component_key = repair::normalize_repair_component(&req.component)?;
        let api_key = credential::load_api_key()?
            .ok_or_else(|| "请先登录 Token Matrix 账号后再使用 AI 修复".to_string())?;

        let attachments_tmp = tempfile::Builder::new()
            .prefix("tm-repair-attachments-")
            .tempdir()
            .map_err(|e| format!("创建附件临时目录失败: {e}"))?;
        let image_paths =
            repair::materialize_repair_attachments(&req.images, attachments_tmp.path())?;

        let started = Instant::now();
        let started_epoch = now_ms();
        self.log.clear_run_tasks();
        {
            let mut s = self.state.lock().unwrap();
            s.ai_repair = AiRepairState {
                running: true,
                phase: AiRepairPhase::Preparing,
                component: Some(component_key.to_owned()),
                engine: None,
                round: 0,
                max_rounds: MAX_REPAIR_ROUNDS,
                started_at: started_epoch,
                elapsed_ms: 0,
                message: format!(
                    "正在准备 {} 的 AI 修复环境...",
                    repair::repair_component_label(component_key)
                ),
                steps: Vec::new(),
                touched_files: Vec::new(),
                pending_question: None,
                has_pending_note: false,
                last_result: None,
            };
        }

        let finish_state = |res: &AiRepairResult| {
            let mut s = self.state.lock().unwrap();
            s.ai_repair.running = false;
            s.ai_repair.phase = if res.ok {
                AiRepairPhase::Succeeded
            } else {
                AiRepairPhase::Failed
            };
            s.ai_repair.engine = res.engine.clone();
            s.ai_repair.round = res.rounds;
            s.ai_repair.elapsed_ms = res.elapsed_ms;
            s.ai_repair.pending_question = None;
            s.ai_repair.has_pending_note = false;
            s.ai_repair.message = if res.ok {
                "AI 修复已完成并通过验收".into()
            } else {
                res.error
                    .clone()
                    .unwrap_or_else(|| "AI 修复未通过最终验收".into())
            };
            s.ai_repair.last_result = Some(res.clone());
        };

        let run_res: Result<AiRepairResult, String> = async {
            let bin_dir = preflight::managed_bin_dir()?;
            let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
            let plan = self.ensure_active_plan_fresh(&api_key, true).await?;
            let repair_config = self.fetch_and_cache_site_config().await.repair;
            let doctor_candidates = plan.doctor_candidates();
            if doctor_candidates.is_empty() {
                return Err("当前账号暂无可用于 AI 修复的模型授权，请检查账号权限".into());
            }

            let broken_id = repair::repair_component_to_id(component_key);
            let broken_cli = broken_id.filter(|id| id.is_cli());

            // 占位测试包模式直接返回确定性成功回执，方便前端/自动化验证
            if self.bundle.manifest.stub {
                let res = AiRepairResult {
                    ok: true,
                    component: component_key.to_owned(),
                    engine: Some("codex".into()),
                    rounds: 1,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    summary: "测试模式模拟 AI 修复完成".into(),
                    error: None,
                    touched_files: Vec::new(),
                };
                return Ok(res);
            }

            let engines = repair::resolve_manual_repair_engines(
                &self.bundle,
                &bin_dir,
                &doctor_candidates,
                broken_cli,
            )
            .await;
            if engines.is_empty() {
                return Err(
                    "本机暂无可运行的 AI 修复工具（Codex / Claude Code / Antigravity CLI 均未就绪），请先重新一键安装"
                        .into(),
                );
            }

            let fallback_id = plan
                .authorized_agents()
                .into_iter()
                .next()
                .unwrap_or(ComponentId::Codex);
            let fault = repair::build_manual_repair_fault(
                component_key,
                &req,
                &repair_config,
                &bin_dir,
                &home,
                self.log.log_file_path().map(PathBuf::from),
                self.progress_briefs(),
                image_paths,
                fallback_id,
            );

            let state_arc = Arc::clone(&self.state);
            let comp_label = repair::repair_component_label(component_key);
            let bd_c = bin_dir.clone();
            let home_c = home.clone();
            let key_c = api_key.clone();
            let plan_c = plan.clone();

            let loop_res = doctor::repair_with_ai_loop_using_engines_with_engine_cb(
                &engines,
                fault,
                &api_key,
                &self.log,
                || self.progress_briefs(),
                move |round, max_rounds, engine_id| {
                    let mut s = state_arc.lock().unwrap();
                    s.ai_repair.running = true;
                    s.ai_repair.phase = AiRepairPhase::Running;
                    s.ai_repair.engine = Some(engine_id.title().to_owned());
                    s.ai_repair.round = round;
                    s.ai_repair.max_rounds = max_rounds;
                    s.ai_repair.message = format!(
                        "正在使用 {} 修复 {}（第 {round}/{max_rounds} 轮）...",
                        engine_id.title(),
                        comp_label
                    );
                },
                |_| {
                    let bd_i = bd_c.clone();
                    let home_i = home_c.clone();
                    let key_i = key_c.clone();
                    let plan_i = plan_c.clone();
                    async move {
                        self.verify_after_manual_repair(
                            component_key,
                            &bd_i,
                            &home_i,
                            &key_i,
                            &plan_i,
                        )
                        .await
                    }
                },
            )
            .await;

            match loop_res {
                Ok((verify_summary, engine_id, rounds)) => Ok(AiRepairResult {
                    ok: true,
                    component: component_key.to_owned(),
                    engine: Some(engine_id.title().to_owned()),
                    rounds,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    summary: verify_summary,
                    error: None,
                    touched_files: Vec::new(),
                }),
                Err(err) => {
                    let last = self.log.last_task();
                    Ok(AiRepairResult {
                        ok: false,
                        component: component_key.to_owned(),
                        engine: last.as_ref().and_then(|t| t.doctor_engine.clone()),
                        rounds: last.as_ref().map(|t| t.rounds).unwrap_or(MAX_REPAIR_ROUNDS),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        summary: last
                            .as_ref()
                            .map(|t| t.summary.clone())
                            .unwrap_or_else(|| err.clone()),
                        error: Some(err),
                        touched_files: Vec::new(),
                    })
                }
            }
        }
        .await;

        let final_res = match run_res {
            Ok(res) => res,
            Err(err) => AiRepairResult {
                ok: false,
                component: component_key.to_owned(),
                engine: None,
                rounds: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                summary: err.clone(),
                error: Some(err),
                touched_files: Vec::new(),
            },
        };

        finish_state(&final_res);

        // 上报手动 AI 修复量化记录（强制 aiFallback = true）
        let snap = self.snapshot();
        if !(self.bundle.manifest.stub && std::env::var_os("TOKEN_MATRIX_SITE_URL").is_none()) {
            let report_payload = self.build_quantitative_report(
                &api_key,
                &snap,
                final_res.error.as_deref(),
                true,
                Some(final_res.elapsed_ms),
                Some(if final_res.ok { "success" } else { "failed" }),
                Some(format!(
                    "[手动 AI 修复:{}] {}",
                    repair::repair_component_label(component_key),
                    final_res.summary
                )),
            );
            let site_root = auth::effective_website_root();
            let secret_r = api_key.to_owned();
            let log_r = self.log.clone();
            let await_for_autorun = std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some();
            let send_repair_report = async move {
                let _ = site_config::submit_install_report(&site_root, &secret_r, &report_payload)
                    .await
                    .map_err(|e| {
                        log_r.write_stage(
                            "WARN",
                            "report.repair",
                            format!("AI 修复报告未送达（不影响修复结果）: {e}"),
                            Some(&secret_r),
                        );
                    });
            };
            if await_for_autorun {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), send_repair_report)
                        .await;
            } else {
                tokio::spawn(send_repair_report);
            }
        }

        Ok(final_res)
    }

    /// 桌面交互式「AI 修复」异步会话入口：
    /// 立即校验互斥、凭据与附件并拉起后台流式自愈会话，支持实时动作流、AI 提问挂起、补充线索纠偏与随时停止。
    pub fn start_ai_repair_session(
        self: &Arc<Self>,
        req: AiRepairRequest,
    ) -> Result<SetupSnapshot, String> {
        let gate_guard = Arc::clone(&self.gate)
            .try_lock_owned()
            .map_err(|_| "当前正在执行安装或 AI 修复，请待完成后再试".to_string())?;

        let component_key = repair::normalize_repair_component(&req.component)?;
        let api_key = credential::load_api_key()?
            .ok_or_else(|| "请先登录 Token Matrix 账号后再使用 AI 修复".to_string())?;

        let attachments_tmp = tempfile::Builder::new()
            .prefix("tm-repair-attachments-")
            .tempdir()
            .map_err(|e| format!("创建附件临时目录失败: {e}"))?;
        let image_paths =
            repair::materialize_repair_attachments(&req.images, attachments_tmp.path())?;

        let (control_tx, mut control_rx) =
            tokio::sync::watch::channel(doctor::RepairControlState::default());

        let started_epoch = now_ms();
        let comp_label = repair::repair_component_label(component_key);
        self.log.clear_run_tasks();

        {
            let mut sess_guard = self.repair_session.lock().unwrap();
            *sess_guard = Some(ActiveRepairSession {
                control_tx,
                reply_tx: None,
                pending_notes: Vec::new(),
                attachments_dir: attachments_tmp.path().to_path_buf(),
                attachment_seq: 1,
            });
        }

        {
            let mut s = self.state.lock().unwrap();
            s.ai_repair = AiRepairState {
                running: true,
                phase: AiRepairPhase::Preparing,
                component: Some(component_key.to_owned()),
                engine: None,
                round: 0,
                max_rounds: MAX_REPAIR_ROUNDS,
                started_at: started_epoch,
                elapsed_ms: 0,
                message: format!("正在准备 {comp_label} 的修复环境..."),
                steps: Vec::new(),
                touched_files: Vec::new(),
                pending_question: None,
                has_pending_note: false,
                last_result: None,
            };
        }

        let snap = self.snapshot();
        let coord = Arc::clone(self);

        tokio::spawn(async move {
            let _gate_guard = gate_guard;
            let _attachments_tmp = attachments_tmp;
            let started = Instant::now();

            let coord_fin = Arc::clone(&coord);
            let key_fin = api_key.clone();
            let finalize = |phase: AiRepairPhase, res: AiRepairResult, msg: String| {
                let coord = Arc::clone(&coord_fin);
                let api_key = key_fin.clone();
                async move {
                    // 仅在自然终态（Succeeded / Failed）上报量化报告，用户主动取消不误报失败。
                    // 在 autorun E2E 模式下先 await 发送完成再置 running=false，防止进程立刻 exit(0) 截断上报请求。
                    let is_quota_err = res
                        .error
                        .as_deref()
                        .is_some_and(models::is_quota_or_subscription_limit_text)
                        || coord.state.lock().unwrap().needs_recharge;
                    if phase != AiRepairPhase::Cancelled
                        && !is_quota_err
                        && !(coord.bundle.manifest.stub
                            && std::env::var_os("TOKEN_MATRIX_SITE_URL").is_none())
                    {
                        let report_snap = coord.snapshot();
                        let report_payload = coord.build_quantitative_report(
                            &api_key,
                            &report_snap,
                            res.error.as_deref(),
                            true,
                            Some(res.elapsed_ms),
                            Some(if res.ok { "success" } else { "failed" }),
                            Some(format!("[手动 AI 修复:{}] {}", comp_label, res.summary)),
                        );
                        let site_root = auth::effective_website_root();
                        let secret_r = api_key.clone();
                        let log_r = coord.log.clone();
                        let await_for_autorun =
                            std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some();
                        let send_fut = async move {
                            let _ = site_config::submit_install_report(
                                &site_root,
                                &secret_r,
                                &report_payload,
                            )
                            .await
                            .map_err(|e| {
                                log_r.write_stage(
                                    "WARN",
                                    "report.repair",
                                    format!("AI 修复报告未送达（不影响修复结果）: {e}"),
                                    Some(&secret_r),
                                );
                            });
                        };
                        if await_for_autorun {
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                send_fut,
                            )
                            .await;
                        } else {
                            tokio::spawn(send_fut);
                        }
                    }

                    {
                        let mut sess_guard = coord.repair_session.lock().unwrap();
                        *sess_guard = None;
                    }
                    {
                        let mut s = coord.state.lock().unwrap();
                        s.ai_repair.running = false;
                        s.ai_repair.phase = phase;
                        s.ai_repair.engine = res.engine.clone();
                        s.ai_repair.round = res.rounds;
                        s.ai_repair.elapsed_ms = res.elapsed_ms;
                        s.ai_repair.pending_question = None;
                        s.ai_repair.has_pending_note = false;
                        Self::merge_repair_touched_files(
                            &mut s.ai_repair,
                            res.touched_files.clone(),
                        );
                        s.ai_repair.message = msg;
                        s.ai_repair.last_result = Some(res);
                    }
                }
            };

            if control_rx.borrow().cancel {
                let res = AiRepairResult {
                    ok: false,
                    component: component_key.to_owned(),
                    engine: None,
                    rounds: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    summary: "已停止修复".into(),
                    error: Some("已停止修复".into()),
                    touched_files: Vec::new(),
                };
                finalize(AiRepairPhase::Cancelled, res, "已停止修复".into()).await;
                return;
            }

            // 占位测试包模式：快速模拟流式步骤与验收，方便离线开发与前端验收
            if coord.bundle.manifest.stub {
                {
                    let mut s = coord.state.lock().unwrap();
                    s.ai_repair.phase = AiRepairPhase::Running;
                    s.ai_repair.engine = Some("Codex CLI".into());
                    s.ai_repair.round = 1;
                    Self::push_repair_step(
                        &mut s.ai_repair,
                        RepairStepKind::Read,
                        format!("检查 {comp_label} 配置与环境"),
                        None,
                    );
                    s.ai_repair.message = format!("检查 {comp_label} 配置与环境");
                }
                tokio::time::sleep(std::time::Duration::from_millis(220)).await;
                if control_rx.borrow().cancel {
                    let res = AiRepairResult {
                        ok: false,
                        component: component_key.to_owned(),
                        engine: Some("Codex CLI".into()),
                        rounds: 1,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        summary: "已停止修复".into(),
                        error: Some("已停止修复".into()),
                        touched_files: Vec::new(),
                    };
                    finalize(AiRepairPhase::Cancelled, res, "已停止修复".into()).await;
                    return;
                }
                let res = AiRepairResult {
                    ok: true,
                    component: component_key.to_owned(),
                    engine: Some("Codex CLI".into()),
                    rounds: 1,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    summary: "测试模式模拟 AI 修复完成".into(),
                    error: None,
                    touched_files: Vec::new(),
                };
                finalize(AiRepairPhase::Succeeded, res, "测试模式模拟 AI 修复完成".into()).await;
                return;
            }

            let prep: Result<_, String> = async {
                let bin_dir = preflight::managed_bin_dir()?;
                let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
                let plan = coord.ensure_active_plan_fresh(&api_key, true).await?;
                let repair_config = coord.fetch_and_cache_site_config().await.repair;
                let doctor_candidates = plan.doctor_candidates();
                if doctor_candidates.is_empty() {
                    return Err("当前账号暂无可用于 AI 修复的模型授权，请检查账号权限".into());
                }
                let broken_cli =
                    repair::repair_component_to_id(component_key).filter(|id| id.is_cli());
                let engines = repair::resolve_manual_repair_engines(
                    &coord.bundle,
                    &bin_dir,
                    &doctor_candidates,
                    broken_cli,
                )
                .await;
                if engines.is_empty() {
                    return Err(
                        "本机暂无可运行的 AI 修复工具（Codex / Claude Code / Antigravity CLI 均未就绪），请先重新一键安装"
                            .into(),
                    );
                }
                let fallback_id = plan
                    .authorized_agents()
                    .into_iter()
                    .next()
                    .unwrap_or(ComponentId::Codex);
                let mut fault = repair::build_manual_repair_fault(
                    component_key,
                    &req,
                    &repair_config,
                    &bin_dir,
                    &home,
                    coord.log.log_file_path().map(PathBuf::from),
                    coord.progress_briefs(),
                    image_paths,
                    fallback_id,
                );
                fault.interactive = true;
                Ok((bin_dir, home, plan, engines, fault))
            }
            .await;

            let (bin_dir, home, plan, engines, fault) = match prep {
                Ok(v) => v,
                Err(err) => {
                    let res = AiRepairResult {
                        ok: false,
                        component: component_key.to_owned(),
                        engine: None,
                        rounds: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        summary: err.clone(),
                        error: Some(err.clone()),
                        touched_files: Vec::new(),
                    };
                    finalize(AiRepairPhase::Failed, res, err).await;
                    return;
                }
            };

            let state_for_ev = Arc::clone(&coord.state);
            let session_for_notes = Arc::clone(&coord.repair_session);
            let state_for_notes = Arc::clone(&coord.state);
            let session_for_wait = Arc::clone(&coord.repair_session);
            let state_for_wait = Arc::clone(&coord.state);
            let coord_for_verify = Arc::clone(&coord);
            let bd_v = bin_dir.clone();
            let home_v = home.clone();
            let key_v = api_key.clone();
            let plan_v = plan.clone();

            let loop_res = doctor::repair_with_ai_session(
                &engines,
                fault,
                &api_key,
                &coord.log,
                doctor::WatchdogConfig::default(),
                &mut control_rx,
                || coord.progress_briefs(),
                move |ev| {
                    let mut s = state_for_ev.lock().unwrap();
                    match ev {
                        doctor::DoctorEvent::RoundStart {
                            round,
                            max_rounds,
                            engine,
                        } => {
                            s.ai_repair.running = true;
                            s.ai_repair.phase = AiRepairPhase::Running;
                            s.ai_repair.engine = Some(engine.title().to_owned());
                            s.ai_repair.round = round;
                            s.ai_repair.max_rounds = max_rounds;
                            s.ai_repair.pending_question = None;
                            s.ai_repair.has_pending_note = false;
                            s.ai_repair.message = if round <= 1 {
                                format!("正在排查 {comp_label}...")
                            } else {
                                format!("正在换方案排查 {comp_label}（第 {round}/{max_rounds} 轮）...")
                            };
                        }
                        doctor::DoctorEvent::Step { kind, text, detail } => {
                            s.ai_repair.message = text.clone();
                            Self::push_repair_step(&mut s.ai_repair, kind, text, detail);
                        }
                        doctor::DoctorEvent::TouchedFiles(files) => {
                            Self::merge_repair_touched_files(&mut s.ai_repair, files);
                        }
                        doctor::DoctorEvent::PhaseMessage(msg) => {
                            s.ai_repair.message = msg;
                        }
                        doctor::DoctorEvent::Verifying { round, engine } => {
                            s.ai_repair.phase = AiRepairPhase::Verifying;
                            s.ai_repair.engine = Some(engine.title().to_owned());
                            s.ai_repair.round = round;
                            s.ai_repair.pending_question = None;
                            s.ai_repair.message = format!("正在验证 {comp_label} 修复结果...");
                        }
                        doctor::DoctorEvent::WaitingUser(q) => {
                            s.ai_repair.phase = AiRepairPhase::WaitingUser;
                            s.ai_repair.pending_question = Some(q);
                            s.ai_repair.has_pending_note = false;
                            s.ai_repair.message = "需要你确认下一步".into();
                        }
                    }
                },
                move || {
                    let drained = {
                        let mut sg = session_for_notes.lock().unwrap();
                        sg.as_mut()
                            .map(|sess| std::mem::take(&mut sess.pending_notes))
                            .unwrap_or_default()
                    };
                    if !drained.is_empty() {
                        let mut st = state_for_notes.lock().unwrap();
                        st.ai_repair.has_pending_note = false;
                    }
                    drained
                },
                move |pending_q| {
                    let session_w = Arc::clone(&session_for_wait);
                    let state_w = Arc::clone(&state_for_wait);
                    async move {
                        let (reply_tx, reply_rx) =
                            tokio::sync::oneshot::channel::<doctor::UserReplyPayload>();
                        {
                            let mut sg = session_w.lock().unwrap();
                            let Some(sess) = sg.as_mut() else {
                                return Err(doctor::UserWaitAbort::Cancelled);
                            };
                            if sess.control_tx.borrow().cancel {
                                return Err(doctor::UserWaitAbort::Cancelled);
                            }
                            sess.reply_tx = Some(reply_tx);
                        }
                        {
                            let mut st = state_w.lock().unwrap();
                            st.ai_repair.phase = AiRepairPhase::WaitingUser;
                            st.ai_repair.pending_question = Some(pending_q);
                            st.ai_repair.has_pending_note = false;
                            st.ai_repair.message = "需要你确认下一步".into();
                        }
                        match reply_rx.await {
                            Ok(payload) => Ok(payload),
                            Err(_) => Err(doctor::UserWaitAbort::Cancelled),
                        }
                    }
                },
                move |_| {
                    let c = Arc::clone(&coord_for_verify);
                    let bd_i = bd_v.clone();
                    let home_i = home_v.clone();
                    let key_i = key_v.clone();
                    let plan_i = plan_v.clone();
                    async move {
                        c.verify_after_manual_repair(
                            component_key,
                            &bd_i,
                            &home_i,
                            &key_i,
                            &plan_i,
                        )
                        .await
                    }
                },
            )
            .await;

            match loop_res {
                Ok(outcome) => {
                    let res = AiRepairResult {
                        ok: true,
                        component: component_key.to_owned(),
                        engine: Some(outcome.engine.title().to_owned()),
                        rounds: outcome.rounds,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        summary: outcome.value,
                        error: None,
                        touched_files: outcome.touched_files,
                    };
                    let done_msg = if matches!(component_key, "codex" | "grok" | "orca" | "ccswitch" | "general") {
                        format!(
                            "{comp_label} 已修复并通过验证；若已打开 Orca，重启即可生效"
                        )
                    } else {
                        format!("{comp_label} 已修复并通过验证")
                    };
                    finalize(AiRepairPhase::Succeeded, res, done_msg).await;
                }
                Err(doctor::RepairLoopError::Cancelled) => {
                    let res = AiRepairResult {
                        ok: false,
                        component: component_key.to_owned(),
                        engine: None,
                        rounds: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        summary: "已停止修复".into(),
                        error: Some("已停止修复".into()),
                        touched_files: Vec::new(),
                    };
                    finalize(AiRepairPhase::Cancelled, res, "已停止修复".into()).await;
                }
                Err(doctor::RepairLoopError::Failed {
                    message,
                    engine,
                    rounds,
                    summary,
                    touched_files,
                }) => {
                    let res = AiRepairResult {
                        ok: false,
                        component: component_key.to_owned(),
                        engine: engine.map(|e| e.title().to_owned()),
                        rounds,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        summary,
                        error: Some(message.clone()),
                        touched_files,
                    };
                    finalize(AiRepairPhase::Failed, res, message).await;
                }
            }
        });

        Ok(snap)
    }

    /// 回答 AI 发起的确认提问（选项或自由文本/截图），立即唤醒挂起会话继续执行。
    pub fn reply_ai_repair(&self, req: RepairReplyRequest) -> Result<SetupSnapshot, String> {
        let opt_label = req
            .option_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let opt_id = req
            .option_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let free_text = req.text.trim();

        let reply_text = match (opt_label.or(opt_id), free_text.is_empty()) {
            (Some(label), true) => label.to_owned(),
            (Some(label), false) => format!("{label}（补充：{free_text}）"),
            (None, false) => free_text.to_owned(),
            (None, true) if !req.images.is_empty() => "（附带截图回复）".to_owned(),
            (None, true) => return Err("请选择一个方案或输入回复内容".into()),
        };

        let (reply_tx, image_paths) = {
            let mut sg = self.repair_session.lock().unwrap();
            let Some(sess) = sg.as_mut() else {
                return Err("当前没有正在进行的 AI 修复会话".into());
            };
            if sess.reply_tx.is_none() {
                return Err("当前没有等待你回复的提问".into());
            }
            let prefix = format!("reply-{}", sess.attachment_seq);
            let paths = repair::materialize_repair_attachments_prefixed(
                &req.images,
                &sess.attachments_dir,
                &prefix,
            )?;
            sess.attachment_seq += 1;
            (sess.reply_tx.take().unwrap(), paths)
        };

        let safe_text = Diagnostics::redact(&reply_text, None);
        {
            let mut s = self.state.lock().unwrap();
            s.ai_repair.phase = AiRepairPhase::Running;
            s.ai_repair.pending_question = None;
            s.ai_repair.has_pending_note = false;
            s.ai_repair.message = "已收到你的选择，正在继续修复...".into();
            Self::push_repair_step(
                &mut s.ai_repair,
                RepairStepKind::User,
                format!("你的回复：{}", Diagnostics::redact_clip(&safe_text, None, 110)),
                None,
            );
        }

        let _ = reply_tx.send(doctor::UserReplyPayload {
            reply_text: safe_text,
            image_paths,
        });
        Ok(self.snapshot())
    }

    /// 在 AI 运行中随时补充新线索/截图；若 `reorient == true` 则立即优雅中断并按新线索续跑（不扣轮次）。
    pub fn note_ai_repair(&self, req: RepairNoteRequest) -> Result<SetupSnapshot, String> {
        let trimmed = req.text.trim();
        if trimmed.is_empty() && req.images.is_empty() {
            return Err("请输入补充线索或粘贴截图".into());
        }

        // 若正好处于等待用户回复状态，将本次输入平滑路由为自由文本答复，消除前端竞态
        let waiting_for_reply = {
            let sg = self.repair_session.lock().unwrap();
            sg.as_ref().is_some_and(|sess| sess.reply_tx.is_some())
        };
        if waiting_for_reply {
            return self.reply_ai_repair(RepairReplyRequest {
                option_id: None,
                option_label: None,
                text: req.text,
                images: req.images,
            });
        }

        let note_text = if trimmed.is_empty() {
            "（附带补充截图）".to_owned()
        } else {
            Diagnostics::redact(trimmed, None)
        };

        {
            let mut sg = self.repair_session.lock().unwrap();
            let Some(sess) = sg.as_mut() else {
                return Err("当前没有正在进行的 AI 修复会话".into());
            };
            let prefix = format!("note-{}", sess.attachment_seq);
            let paths = repair::materialize_repair_attachments_prefixed(
                &req.images,
                &sess.attachments_dir,
                &prefix,
            )?;
            sess.attachment_seq += 1;
            sess.pending_notes.push(RepairUserNote {
                text: note_text.clone(),
                image_paths: paths,
                at: now_ms(),
            });
            if req.reorient {
                sess.control_tx.send_modify(|c| {
                    c.reorient_gen = c.reorient_gen.saturating_add(1);
                });
            }
        }

        {
            let mut s = self.state.lock().unwrap();
            Self::push_repair_step(
                &mut s.ai_repair,
                RepairStepKind::User,
                format!("补充：{}", Diagnostics::redact_clip(&note_text, None, 110)),
                None,
            );
            s.ai_repair.has_pending_note = !req.reorient;
            if req.reorient {
                s.ai_repair.message = "正在按你的新线索调整修复方案...".into();
            }
        }

        Ok(self.snapshot())
    }

    /// 立即按已记录的补充线索优雅中止当前步并重算（不扣失败轮次）。
    pub fn reorient_ai_repair(&self) -> Result<SetupSnapshot, String> {
        {
            let sg = self.repair_session.lock().unwrap();
            let Some(sess) = sg.as_ref() else {
                return Err("当前没有正在进行的 AI 修复会话".into());
            };
            if sess.reply_tx.is_some() {
                return Err("当前正在等待你回答 AI 的提问".into());
            }
            sess.control_tx.send_modify(|c| {
                c.reorient_gen = c.reorient_gen.saturating_add(1);
            });
        }
        {
            let mut s = self.state.lock().unwrap();
            s.ai_repair.has_pending_note = false;
            s.ai_repair.message = "正在按你的新线索立即调整...".into();
        }
        Ok(self.snapshot())
    }

    /// 优雅停止当前交互式 AI 修复会话并释放子进程。
    pub fn cancel_ai_repair(&self) -> Result<SetupSnapshot, String> {
        {
            let mut sg = self.repair_session.lock().unwrap();
            if let Some(sess) = sg.as_mut() {
                sess.control_tx.send_modify(|c| {
                    c.cancel = true;
                });
                let _ = sess.reply_tx.take();
            }
        }
        {
            let mut s = self.state.lock().unwrap();
            if s.ai_repair.phase.is_active() {
                s.ai_repair.message = "正在停止修复...".into();
                s.ai_repair.pending_question = None;
                s.ai_repair.has_pending_note = false;
            }
        }
        Ok(self.snapshot())
    }

    async fn verify_after_manual_repair(
        &self,
        component_key: &str,
        bin_dir: &std::path::Path,
        home: &std::path::Path,
        api_key: &str,
        plan: &ModelPlan,
    ) -> Result<String, String> {
        let site_cfg = self.state.lock().unwrap().site_config.clone();
        let selection = plan.to_agent_selection_with_site(site_cfg.as_ref());
        let expected_codex_models = Self::probe_model_ids(&plan.codex);

        match component_key {
            "claude" | "codex" | "agy" | "grok" => {
                let id = repair::repair_component_to_id(component_key)
                    .ok_or_else(|| "未知 CLI 组件".to_string())?;
                let agent_plan = plan
                    .plan_for(id)
                    .filter(|p| p.authorized)
                    .ok_or_else(|| format!("当前账号未授权 {}", id.title()))?;
                let prior_bin = self.state.lock().unwrap().installed_paths.get(&id).cloned();
                let mut resolved = self
                    .resolve_active_cli_after_repair(id, bin_dir, home, prior_bin.as_deref())
                    .await
                    .ok_or_else(|| format!("未检测到可用的 {} 可执行文件", id.title()))?;
                let ver_out = verify::verify_cli_version(id, &resolved.binary_path).await?;
                if resolved.version.is_none() {
                    resolved.version = cli::extract_semver_from_version_output(&ver_out);
                }
                verify::verify_orca_cli_readiness(
                    bin_dir,
                    home,
                    &[id],
                    &[(id, resolved.binary_path.clone())],
                    if id == ComponentId::Codex {
                        &expected_codex_models
                    } else {
                        &[]
                    },
                    &selection.claude_tiers,
                    selection.codex_remote_catalog_url.as_deref(),
                    selection.claude_gateway_discovery_enabled,
                )?;
                let specs = Self::effective_probe_specs(agent_plan);
                // 注意：手动 AI 修复绝不开启一次性免用量探针窗口（nonce = None）
                let results = self
                    .probe_cli_models_seq(id, &resolved.binary_path, api_key, &specs, home, None)
                    .await;
                self.update_row_probes(id, results.clone());
                let failed: Vec<&ModelProbeResult> = results.iter().filter(|r| !r.ok).collect();
                if !failed.is_empty() {
                    if failed.iter().any(|f| {
                        f.error
                            .as_deref()
                            .is_some_and(models::is_subscription_quota_limited_text)
                    }) {
                        self.set_needs_recharge_with_action(
                            models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.to_owned(),
                            Some(auth::SUBSCRIPTION_INSTALLER_PATH.to_owned()),
                        );
                        return Err(models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into());
                    }
                    if failed
                        .iter()
                        .any(|f| f.error.as_deref().is_some_and(models::is_quota_exhausted_text))
                    {
                        self.set_needs_recharge(true);
                        return Err("当前模型钱包余额不足，请前往官网充值后继续".into());
                    }
                    let msg = failed
                        .iter()
                        .map(|f| {
                            format!(
                                "{}({})",
                                f.model,
                                f.error.as_deref().unwrap_or("验证失败")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("；");
                    return Err(format!("{} 主模型验收未通过：{msg}", id.title()));
                }
                self.sync_cli_metadata_after_repair(
                    id,
                    &resolved,
                    home,
                    results.len(),
                    results.len(),
                    true,
                    true,
                )
                .await;
                let restart_note = if id == ComponentId::Codex || id == ComponentId::Grok {
                    "；若已打开 Orca，重启即可生效"
                } else {
                    ""
                };
                Ok(format!(
                    "{} 配置清洁度检查及 {}/{} 个主模型验收全部通过{restart_note}",
                    id.title(),
                    results.len(),
                    results.len()
                ))
            }
            "orca" | "ccswitch" => {
                let id = repair::repair_component_to_id(component_key)
                    .ok_or_else(|| "未知桌面组件".to_string())?;
                if self.bundle.manifest.components.contains_key(&id) {
                    let floor = self.effective_desktop_floor(id);
                    match desktop::inspect_installed_desktop(id, &floor) {
                        DesktopInspection::Satisfied(app) => {
                            self.record_path(id, app.executable);
                        }
                        DesktopInspection::NeedsUpgrade { reason, .. } => {
                            return Err(format!("{} 版本未达标: {reason}", id.title()));
                        }
                        DesktopInspection::Missing => {
                            return Err(format!("本机未检测到已安装的 {}", id.title()));
                        }
                    }
                }
                let cc_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
                ccswitch::ensure_ccswitch_safe_for_sync(home, cc_running)?;
                let installed_auth: Vec<ComponentId> = plan
                    .authorized_agents()
                    .into_iter()
                    .filter(|cid| cli::detect_managed_cli(*cid, bin_dir).is_some())
                    .collect();
                if !installed_auth.is_empty() {
                    let resolved_bins: Vec<(ComponentId, PathBuf)> = installed_auth
                        .iter()
                        .filter_map(|&cid| {
                            cli::detect_managed_cli(cid, bin_dir).map(|p| (cid, p))
                        })
                        .collect();
                    verify::verify_orca_cli_readiness(
                        bin_dir,
                        home,
                        &installed_auth,
                        &resolved_bins,
                        &expected_codex_models,
                        &selection.claude_tiers,
                        selection.codex_remote_catalog_url.as_deref(),
                        selection.claude_gateway_discovery_enabled,
                    )?;
                }
                self.update_row(id, StepStatus::Ready, "已完成，可直接使用");
                Ok(format!(
                    "{} 与关联 CLI 环境校验全部通过；若已打开 Orca，重启即可生效",
                    id.title()
                ))
            }
            _ => {
                let cc_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
                ccswitch::ensure_ccswitch_safe_for_sync(home, cc_running)?;
                let installed_auth: Vec<ComponentId> = plan
                    .authorized_agents()
                    .into_iter()
                    .filter(|cid| cli::detect_managed_cli(*cid, bin_dir).is_some())
                    .collect();
                if installed_auth.is_empty() {
                    return Err("本机尚未安装任何已授权的编程助手 CLI".into());
                }
                let resolved_bins: Vec<(ComponentId, PathBuf)> = installed_auth
                    .iter()
                    .filter_map(|&cid| {
                        cli::detect_managed_cli(cid, bin_dir).map(|p| (cid, p))
                    })
                    .collect();
                verify::verify_orca_cli_readiness(
                    bin_dir,
                    home,
                    &installed_auth,
                    &resolved_bins,
                    &expected_codex_models,
                    &selection.claude_tiers,
                    selection.codex_remote_catalog_url.as_deref(),
                    selection.claude_gateway_discovery_enabled,
                )?;
                let mut verified_titles = Vec::new();
                for cid in installed_auth {
                    let prior_bin = self.state.lock().unwrap().installed_paths.get(&cid).cloned();
                    let mut resolved = self
                        .resolve_active_cli_after_repair(cid, bin_dir, home, prior_bin.as_deref())
                        .await
                        .ok_or_else(|| format!("未找到 {}", cid.title()))?;
                    if resolved.version.is_none() {
                        if let Ok(ver_out) = verify::verify_cli_version(cid, &resolved.binary_path).await {
                            resolved.version = cli::extract_semver_from_version_output(&ver_out);
                        }
                    }
                    let agent_plan = plan.plan_for(cid).unwrap();
                    let specs = Self::effective_probe_specs(agent_plan);
                    let results = self
                        .probe_cli_models_seq(cid, &resolved.binary_path, api_key, &specs, home, None)
                        .await;
                    self.update_row_probes(cid, results.clone());
                    let failed: Vec<&ModelProbeResult> =
                        results.iter().filter(|r| !r.ok).collect();
                    if !failed.is_empty() {
                        if failed.iter().any(|f| {
                            f.error
                                .as_deref()
                                .is_some_and(models::is_subscription_quota_limited_text)
                        }) {
                            self.set_needs_recharge_with_action(
                                models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.to_owned(),
                                Some(auth::SUBSCRIPTION_INSTALLER_PATH.to_owned()),
                            );
                            return Err(models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into());
                        }
                        if failed
                            .iter()
                            .any(|f| f.error.as_deref().is_some_and(models::is_quota_exhausted_text))
                        {
                            self.set_needs_recharge(true);
                            return Err("当前模型钱包余额不足，请前往官网充值后继续".into());
                        }
                        let names = failed
                            .iter()
                            .map(|f| f.model.as_str())
                            .collect::<Vec<_>>()
                            .join("、");
                        return Err(format!("{} 模型验收未通过: {names}", cid.title()));
                    }
                    self.sync_cli_metadata_after_repair(
                        cid,
                        &resolved,
                        home,
                        results.len(),
                        results.len(),
                        true,
                        true,
                    )
                    .await;
                    verified_titles.push(cid.title());
                }
                Ok(format!(
                    "通用环境体检通过（已验证 {}）；若已打开 Orca，重启即可生效",
                    verified_titles.join(" / ")
                ))
            }
        }
    }

    async fn ensure_active_plan_fresh(
        &self,
        api_key: &str,
        force_live: bool,
    ) -> Result<ModelPlan, String> {
        let fp = credential::key_fingerprint(api_key);
        let offline_stub =
            self.bundle.manifest.stub && std::env::var_os("TOKEN_MATRIX_GATEWAY_URL").is_none();
        if !force_live || offline_stub {
            let guard = self.state.lock().unwrap();
            if let Some(existing) = &guard.active_plan {
                if existing.key_fingerprint == fp && !guard.needs_recharge {
                    return Ok(existing.clone());
                }
            }
        }

        self.check_site_install_balance(api_key).await?;

        match models::verify_key_and_plan(api_key, &self.log).await {
            Ok(mut plan) => {
                let site_cfg = self
                    .fetch_and_cache_site_config_with_key(Some(api_key))
                    .await;
                models::apply_curated_probe_models(&mut plan, &site_cfg.probe_models);
                self.set_needs_recharge(false);
                self.clear_quota_failed_rows();
                self.apply_model_plan_with_secret(plan.clone(), Some(api_key));
                Ok(plan)
            }
            Err(err) if models::is_quota_or_subscription_limit_text(&err) => {
                self.set_billing_block_from_error(&err);
                Err(err)
            }
            Err(err) if offline_stub => {
                self.log.record(
                    format!(
                        "[开发占位] 网关未连接 ({err})，在 --stub 模式下使用本地模拟模型规划"
                    ),
                    Some(api_key),
                );
                let fallback = ModelPlan {
                    key_fingerprint: fp,
                    total_models: 4,
                    families: vec!["gpt".into(), "claude".into(), "gemini".into(), "grok".into()],
                    codex: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("gpt-5.2-codex".into()),
                        candidate_count: 1,
                        candidate_models: vec!["gpt-5.2-codex".into()],
                        probe_models: vec![ProbeModelSpec {
                            id: "gpt-5.2-codex".into(),
                            tier: "旗舰".into(),
                        }],
                    },
                    claude: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("claude-sonnet-4-5".into()),
                        candidate_count: 1,
                        candidate_models: vec!["claude-sonnet-4-5".into()],
                        probe_models: vec![ProbeModelSpec {
                            id: "claude-sonnet-4-5".into(),
                            tier: "日常".into(),
                        }],
                    },
                    agy: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("gemini-2.5-pro".into()),
                        candidate_count: 1,
                        candidate_models: vec!["gemini-2.5-pro".into()],
                        probe_models: vec![ProbeModelSpec {
                            id: "gemini-2.5-pro".into(),
                            tier: "旗舰".into(),
                        }],
                    },
                    grok: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("grok-4.7".into()),
                        candidate_count: 1,
                        candidate_models: vec!["grok-4.7".into()],
                        probe_models: vec![ProbeModelSpec {
                            id: "grok-4.7".into(),
                            tier: "旗舰".into(),
                        }],
                    },
                    doctor_model: Some("gpt-5.2-codex".into()),
                    claude_catalog: Vec::new(),
                    codex_curated_models: Vec::new(),
                };
                self.apply_model_plan(fallback.clone());
                Ok(fallback)
            }
            Err(err) => Err(err),
        }
    }

    async fn execute_pipeline(&self, api_key: &str) -> Result<(), String> {
        preflight::verify_host_compatibility(&self.bundle)?;
        let bin_dir = preflight::managed_bin_dir()?;
        let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
        let plan = self.ensure_active_plan_fresh(api_key, true).await?;
        let doctor_candidates = plan.doctor_candidates();
        let has_doctor = !doctor_candidates.is_empty();

        // 开发占位包模式：按新流水线顺序核验清单 SHA-256（Orca 始终必装），未授权 Agent 保持 Skipped。
        if self.bundle.manifest.stub {
            preflight::prepare_managed_bin_dir(&bin_dir)?;
            self.log.record(
                "当前为开发占位包 (--stub)，按模型授权规划执行清单校验",
                Some(api_key),
            );
            for id in PIPELINE_ORDER {
                if id.is_cli() && !plan.is_agent_authorized(id) {
                    self.update_row(id, StepStatus::Skipped, "当前密钥未包含，已跳过");
                    continue;
                }
                self.update_row(id, StepStatus::Installing, "准备中...");
                if !self.bundle.is_thin() {
                    self.bundle.verify_artifact(id)?;
                }
                self.update_row(id, StepStatus::Ready, "测试校验通过");
            }
            return Ok(());
        }

        // 注册懒开启的安装探针免扣窗口上下文（直到首次真正需要调用模型网关——自动 AI 自愈或 Stage 3 模型探针——才发起 /probe/start，
        // 避免下载数百 MB 安装包期间提前耗尽 TTL），流水线结束（无论成败）时无条件关闭结算。
        let all_probe_models = Self::collect_install_window_models(&plan, &doctor_candidates);
        let site_root = auth::effective_website_root();
        self.init_probe_window_context(&site_root, api_key, all_probe_models)
            .await;

        let res = self
            .execute_real_pipeline(api_key, &bin_dir, &home, &plan, &doctor_candidates, has_doctor)
            .await;

        self.close_probe_window_context().await;
        res
    }

    async fn execute_real_pipeline(
        &self,
        api_key: &str,
        bin_dir: &std::path::Path,
        home: &std::path::Path,
        plan: &ModelPlan,
        doctor_candidates: &[doctor::DoctorCandidate],
        has_doctor: bool,
    ) -> Result<(), String> {
        let bin_dir = bin_dir.to_path_buf();
        let home = home.to_path_buf();
        let local_app_data = dirs::data_local_dir();

        // 阶段 0（存量老版本无感迁移）：自动清理 v0.1~v0.4.2 私有隔离目录残缺单文件与旧 PATH，再进入官方标准落盘
        let mig_report =
            preflight::migrate_legacy_installations(&home, local_app_data.as_deref(), true);
        if mig_report.detected {
            self.log.write_stage(
                "INFO",
                "legacy_migrate",
                format!(
                    "检测到旧版单文件安装残留，迁移结果={}，清理项={}",
                    mig_report.outcome,
                    mig_report.cleaned_paths.join(", ")
                ),
                Some(api_key),
            );
        }
        self.state.lock().unwrap().legacy_migration = Some(mig_report);

        // 阶段 0A（最高优先级基石）：确保官方标准 CLI 目录就绪并优先安装 Codex CLI 完整包
        if let Err(err) = preflight::prepare_managed_bin_dir(&bin_dir) {
            if has_doctor {
                let fault = self
                    .build_fault_context(
                        ComponentId::Codex,
                        "preflight",
                        format!("创建并确保受管工具目录 {} 可写", bin_dir.display()),
                        vec![format!("目录 {} 存在且当前用户具备创建/写入权限", bin_dir.display())],
                        err.clone(),
                        None,
                        None,
                        &bin_dir,
                        &home,
                    )
                    .await;
                let bin_dir_c = bin_dir.clone();
                doctor::repair_with_ai_loop(
                    &self.bundle,
                    fault,
                    api_key,
                    &doctor_candidates,
                    None,
                    &self.log,
                    || self.progress_briefs(),
                    |r, max| {
                        self.update_row(
                            ComponentId::Codex,
                            StepStatus::Healing,
                            format!("正在自动处理环境异常 ({r}/{max})..."),
                        );
                    },
                    |_| {
                        let bd = bin_dir_c.clone();
                        async move { preflight::prepare_managed_bin_dir(&bd) }
                    },
                )
                .await?;
            } else {
                return Err(err);
            }
        }

        self.log.record(
            format!("环境预检通过，受管工具目录: {}", bin_dir.display()),
            Some(api_key),
        );

        for id in ComponentId::CLIS {
            if !plan.is_agent_authorized(id) {
                self.update_row(id, StepStatus::Skipped, "当前密钥未包含，已跳过");
            }
        }

        // 先行安装首选自愈引擎 Codex CLI（含 3 次退避重试 + 多 CLI 兜底自愈）；
        // 若 Codex 阶段失败且当时尚无其他已安装 CLI，不阻塞后续安装，待 Claude Code / Antigravity CLI 落盘后再由阶段 1B 反向互助修复。
        let mut codex_bin = if plan.is_agent_authorized(ComponentId::Codex) {
            let pre_codex = self
                .preload_cli_artifact_with_retries(
                    ComponentId::Codex,
                    true,
                    &bin_dir,
                    &home,
                    api_key,
                    &doctor_candidates,
                    3,
                )
                .await;
            self.install_preloaded_cli(
                ComponentId::Codex,
                pre_codex,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            )
            .await
        } else {
            None
        };

        // 前置联动预检：先校验运行中的 PROXY_MANAGED 本地代理接管冲突，再在非代理模式下确定性温和退出需升级的旧版 CC Switch
        let ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        let proxy_state = match ccswitch::ensure_ccswitch_safe_for_sync(&home, ccswitch_running) {
            Ok(st) => st,
            Err(err_msg) => {
                if has_doctor {
                    let fault = self
                        .build_fault_context(
                            ComponentId::Ccswitch,
                            "preflight_proxy",
                            "安全退出启用了 PROXY_MANAGED 本地代理的 CC Switch 或关闭本地代理，解除配置同步阻塞".into(),
                            vec!["CC Switch 代理接管已解除，允许安全写入直连配置".into()],
                            err_msg.clone(),
                            None,
                            None,
                            &bin_dir,
                            &home,
                        )
                        .await;
                    let home_c = home.clone();
                    doctor::repair_with_ai_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        &doctor_candidates,
                        None,
                        &self.log,
                        || self.progress_briefs(),
                        |r, max| {
                            self.update_row(
                                ComponentId::Ccswitch,
                                StepStatus::Healing,
                                format!("正在自动处理代理冲突 ({r}/{max})..."),
                            );
                        },
                        |_| {
                            let hc = home_c.clone();
                            async move {
                                let running =
                                    desktop::is_desktop_process_running(ComponentId::Ccswitch);
                                ccswitch::ensure_ccswitch_safe_for_sync(&hc, running)
                            }
                        },
                    )
                    .await?
                } else {
                    return Err(err_msg);
                }
            }
        };
        let ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        if !ccswitch_running && proxy_state.is_active_or_residual() {
            self.log.record(
                format!(
                    "[CC Switch 预检] 检测到上次未清理的本地代理占位符 (PROXY_MANAGED: {}) 且 CC Switch 未运行，将在配置阶段自动隔离修复",
                    proxy_state.affected_clients().join(", ")
                ),
                Some(api_key),
            );
        }

        if self
            .bundle
            .manifest
            .components
            .contains_key(&ComponentId::Ccswitch)
        {
            let cc_floor = self.effective_desktop_floor(ComponentId::Ccswitch);
            let needs_upgrade = matches!(
                desktop::inspect_installed_desktop(ComponentId::Ccswitch, &cc_floor),
                DesktopInspection::NeedsUpgrade { .. }
            );
            let proxy_busy =
                ccswitch_running && ccswitch::inspect_proxy_managed_state(&home).is_active_or_residual();
            if plan_running_ccswitch_upgrade_action(ccswitch_running, needs_upgrade, proxy_busy)
                == RunningCcswitchUpgradeAction::GracefulStopFirst
            {
                self.update_row(
                    ComponentId::Ccswitch,
                    StepStatus::Installing,
                    "正在退出旧版以准备升级...",
                );
                self.log.record(
                    format!(
                        "检测到旧版 CC Switch 正在后台运行（非代理模式，低于最低要求 v{cc_floor}），正在温和退出以准备覆盖升级"
                    ),
                    Some(api_key),
                );
                let stopped = desktop::stop_desktop_process_gracefully(ComponentId::Ccswitch).await
                    || !desktop::is_desktop_process_running(ComponentId::Ccswitch);
                if stopped {
                    self.log.record(
                        "已温和退出旧版 CC Switch，继续执行覆盖升级",
                        Some(api_key),
                    );
                } else {
                    let err_msg = format!(
                        "检测到本机已安装的旧版 CC Switch 正在后台运行，低于最低要求 v{cc_floor}，温和退出未成功，需退出后才能覆盖升级"
                    );
                    if has_doctor {
                        let fault = self
                            .build_fault_context(
                                ComponentId::Ccswitch,
                                "preflight_ccswitch",
                                "安全关闭正在后台运行的旧版 CC Switch 进程以便完成无损覆盖升级".into(),
                                vec!["CC Switch 后台进程已退出且无残留进程锁".into()],
                                err_msg.clone(),
                                None,
                                None,
                                &bin_dir,
                                &home,
                            )
                            .await;
                        doctor::repair_with_ai_loop(
                            &self.bundle,
                            fault,
                            api_key,
                            &doctor_candidates,
                            None,
                            &self.log,
                            || self.progress_briefs(),
                            |r, max| {
                                self.update_row(
                                    ComponentId::Ccswitch,
                                    StepStatus::Healing,
                                    format!("旧版进程退出受阻，正在自动处理 ({r}/{max})..."),
                                );
                            },
                            |_| async {
                                if desktop::is_desktop_process_running(ComponentId::Ccswitch) {
                                    Err("旧版 CC Switch 进程仍在后台运行".into())
                                } else {
                                    Ok(())
                                }
                            },
                        )
                        .await?;
                    } else {
                        return Err(err_msg);
                    }
                }
            }
        }

        // 阶段 0B：限流并行预下载其余组件（信号量上限 2 个并发组件，防止多个百兆大包互抢带宽）
        let (pre_claude, pre_agy, pre_grok, pre_ccswitch, pre_orca) = tokio::join!(
            self.preload_cli_artifact_with_retries(
                ComponentId::Claude,
                plan.is_agent_authorized(ComponentId::Claude),
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
                2,
            ),
            self.preload_cli_artifact_with_retries(
                ComponentId::Agy,
                plan.is_agent_authorized(ComponentId::Agy),
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
                2,
            ),
            self.preload_cli_artifact_with_retries(
                ComponentId::Grok,
                plan.is_agent_authorized(ComponentId::Grok),
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
                2,
            ),
            self.preload_desktop_artifact(
                ComponentId::Ccswitch,
                true,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            ),
            self.preload_desktop_artifact(
                ComponentId::Orca,
                true,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            ),
        );

        // 阶段 1：安装其余已授权 CLI（各自独立容错 + 多轮 AI 自愈，单个异常不阻塞其余组件）
        let (mut claude_bin, mut agy_bin, mut grok_bin) = tokio::join!(
            self.install_preloaded_cli(
                ComponentId::Claude,
                pre_claude,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            ),
            self.install_preloaded_cli(
                ComponentId::Agy,
                pre_agy,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            ),
            self.install_preloaded_cli(
                ComponentId::Grok,
                pre_grok,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            ),
        );

        // 阶段 1B（跨 CLI 互助修复）：若某个已授权 CLI 安装失败（例如 Codex 或 Grok 失败）而此时已有其他 CLI 安装成功，
        // 按 Codex -> Claude Code -> Antigravity CLI 顺序从已安装 CLI 中选出可用引擎对其进行二次自愈修复。
        if has_doctor && (codex_bin.is_some() || claude_bin.is_some() || agy_bin.is_some()) {
            if plan.is_agent_authorized(ComponentId::Codex) && codex_bin.is_none() {
                if let Some(healed) = self
                    .cross_cli_heal_failed_cli(
                        ComponentId::Codex,
                        &bin_dir,
                        &home,
                        api_key,
                        &doctor_candidates,
                    )
                    .await
                {
                    codex_bin = Some(healed);
                }
            }
            if plan.is_agent_authorized(ComponentId::Claude) && claude_bin.is_none() {
                if let Some(healed) = self
                    .cross_cli_heal_failed_cli(
                        ComponentId::Claude,
                        &bin_dir,
                        &home,
                        api_key,
                        &doctor_candidates,
                    )
                    .await
                {
                    claude_bin = Some(healed);
                }
            }
            if plan.is_agent_authorized(ComponentId::Agy) && agy_bin.is_none() {
                if let Some(healed) = self
                    .cross_cli_heal_failed_cli(
                        ComponentId::Agy,
                        &bin_dir,
                        &home,
                        api_key,
                        &doctor_candidates,
                    )
                    .await
                {
                    agy_bin = Some(healed);
                }
            }
            if plan.is_agent_authorized(ComponentId::Grok) && grok_bin.is_none() {
                if let Some(healed) = self
                    .cross_cli_heal_failed_cli(
                        ComponentId::Grok,
                        &bin_dir,
                        &home,
                        api_key,
                        &doctor_candidates,
                    )
                    .await
                {
                    grok_bin = Some(healed);
                }
            }
        }

        if codex_bin.is_some() || claude_bin.is_some() || agy_bin.is_some() || grok_bin.is_some() {
            let official_dirs = preflight::official_cli_path_dirs(&home, local_app_data.as_deref());
            if let Err(err) = env::ensure_user_paths(&official_dirs) {
                let mut healed_path = false;
                if has_doctor {
                    let dirs_desc = official_dirs
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let fault = self
                        .build_fault_context(
                            ComponentId::Codex,
                            "ensure_path",
                            format!("将官方标准 CLI 目录 ({dirs_desc}) 持久化加入当前用户 PATH 环境变量"),
                            vec![format!("用户 PATH 已包含 {dirs_desc} 且 env::ensure_user_paths 成功返回")],
                            err.clone(),
                            None,
                            None,
                            &bin_dir,
                            &home,
                        )
                        .await;
                    let dirs_c = official_dirs.clone();
                    if doctor::repair_with_ai_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        &doctor_candidates,
                        None,
                        &self.log,
                        || self.progress_briefs(),
                        |_, _| {},
                        |_| {
                            let dirs_i = dirs_c.clone();
                            async move { env::ensure_user_paths(&dirs_i) }
                        },
                    )
                    .await
                    .is_ok()
                    {
                        healed_path = true;
                        self.log
                            .record("经 AI 自愈完成官方标准 PATH 持久化注入与环境广播", Some(api_key));
                    }
                }
                if !healed_path {
                    self.log.record(
                        format!(
                            "[PATH 提示] 写入用户 PATH 未完成（可手动将 {} 加入 PATH）: {err}",
                            bin_dir.display()
                        ),
                        Some(api_key),
                    );
                }
            } else {
                self.log
                    .record("已完成官方标准 PATH 持久化注入与环境广播", Some(api_key));
            }

            let shadowed = env::detect_shadowed_cli_binaries(&bin_dir);
            if !shadowed.is_empty() {
                let desc = shadowed
                    .iter()
                    .map(|s| format!("{} -> {}", s.binary_name, s.shadowing_path.display()))
                    .collect::<Vec<_>>()
                    .join("; ");
                self.log.record(
                    format!(
                        "[多路径提示] 检测到系统 PATH 中排在受管目录之前的旧版 CLI（启动 Orca 时将自动置顶受管稳定版）: {desc}"
                    ),
                    Some(api_key),
                );
            }
        }

        // 阶段 2：安装并配置 CC Switch（即使 CC Switch 桌面程序本身安装异常，也照常落盘 CLI 配置，保证 CLI 立即可用）
        let _ = self
            .install_preloaded_desktop(
                ComponentId::Ccswitch,
                pre_ccswitch,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            )
            .await;

        let site_cfg_cached = self.state.lock().unwrap().site_config.clone();
        let selection = plan.to_agent_selection_with_site(site_cfg_cached.as_ref());
        // 若 CC Switch 正在后台托盘运行且未启用本地代理接管，先温和退出旧进程再同步 DB 与 settings.json，
        // 避免运行中托盘进程的内存旧态覆盖新激活的 token-matrix 配置。
        let mut ccswitch_running_now = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        if ccswitch_running_now && !ccswitch::inspect_proxy_managed_state(&home).is_active_or_residual()
        {
            self.log.record(
                "检测到 CC Switch 正在后台运行（非代理模式），温和刷新进程以确保 token-matrix 立即激活生效",
                Some(api_key),
            );
            if desktop::stop_desktop_process_gracefully(ComponentId::Ccswitch).await {
                ccswitch_running_now = false;
            }
        }
        let seed_res = match ccswitch::seed_silent_configuration_with_state(
            &home,
            api_key,
            &selection,
            ccswitch_running_now,
        ) {
            Ok(summary) => Ok(summary),
            Err(err) => {
                if has_doctor {
                    let fault = self
                        .build_fault_context(
                            ComponentId::Ccswitch,
                            "seed_config",
                            "解除配置文件权限、SQLite 数据库锁或代理冲突，使客户端 Live 配置与 CC Switch 激活态成功落盘".into(),
                            vec![
                                "~/.claude/settings.json、~/.codex/{config.toml,auth.json}、~/.gemini/config/config.json 可正常写入".into(),
                                "若存在 ~/.cc-switch/cc-switch.db 与 settings.json，无锁占且可同步激活 token-matrix".into(),
                            ],
                            err.clone(),
                            None,
                            None,
                            &bin_dir,
                            &home,
                        )
                        .await;
                    let home_c = home.clone();
                    let sel_c = selection.clone();
                    let key_c = api_key.to_owned();
                    doctor::repair_with_ai_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        &doctor_candidates,
                        None,
                        &self.log,
                        || self.progress_briefs(),
                        |r, max| {
                            self.update_row(
                                ComponentId::Ccswitch,
                                StepStatus::Healing,
                                format!("正在自动修复配置异常 ({r}/{max})..."),
                            );
                        },
                        |_| {
                            let hc = home_c.clone();
                            let sc = sel_c.clone();
                            let kc = key_c.clone();
                            async move {
                                let running =
                                    desktop::is_desktop_process_running(ComponentId::Ccswitch);
                                ccswitch::seed_silent_configuration_with_state(&hc, &kc, &sc, running)
                            }
                        },
                    )
                    .await
                } else {
                    Err(err)
                }
            }
        };

        let config_seeded = match seed_res {
            Ok(seed_summary) => {
                // 若 seed_config 阶段曾触发 AI 自愈将 CC Switch 置为 Healing，自愈通过后恢复其就绪状态
                let cc_was_healing = self
                    .state
                    .lock()
                    .unwrap()
                    .rows
                    .get(&ComponentId::Ccswitch)
                    .is_some_and(|r| r.status == StepStatus::Healing);
                if cc_was_healing {
                    self.update_row(
                        ComponentId::Ccswitch,
                        StepStatus::Ready,
                        "已完成配置修复与同步，可直接使用",
                    );
                }
                if seed_summary.cleaned_orphan_proxy {
                    self.log.record(
                        "[CC Switch 自愈] 已隔离备份并清理残留的本地代理占位符 (PROXY_MANAGED)，恢复直连配置",
                        Some(api_key),
                    );
                }
                if seed_summary.cleaned_legacy_codex_providers > 0 {
                    self.log.record(
                        format!(
                            "[CC Switch 清理] 已清理 {} 张历史重复 Token Matrix Codex 旧卡，保留最新唯一 token-matrix 配置",
                            seed_summary.cleaned_legacy_codex_providers
                        ),
                        Some(api_key),
                    );
                }
                if seed_summary.ccswitch_was_running {
                    self.log.record(
                        "已完成配置落盘（检测到 CC Switch 正在运行，重新打开其主窗口即可刷新供应商列表；若已打开 Orca，重启即可生效）",
                        Some(api_key),
                    );
                } else {
                    self.log.record(
                        "已完成 CC Switch 与各已授权编程助手配置落盘（若已打开 Orca，重启即可生效）",
                        Some(api_key),
                    );
                }
                let authorized_clis = plan.authorized_agents();
                let _ = self.sync_tm_media_non_fatal(&bin_dir, &home, &authorized_clis, api_key);
                true
            }
            Err(err) => {
                self.log.record_task_summary(
                    DoctorTaskRecord {
                        component: ComponentId::Ccswitch.as_str().to_owned(),
                        stage: "seed_config".into(),
                        deterministic_error: err.clone(),
                        doctor_triggered: has_doctor,
                        doctor_engine: None,
                        engine_source: None,
                        trigger_code: Some("gate3_config_conflict".into()),
                        post_verify_passed: Some(false),
                        doctor_model: plan.primary_doctor_model().map(str::to_owned),
                        outcome: "seed_failed".into(),
                        rounds: 0,
                        exit_code: None,
                        elapsed_ms: 0,
                        summary: format!("写入客户端配置文件失败: {err}"),
                    },
                    Some(api_key),
                );
                self.log
                    .record(format!("[配置提示] 写入客户端配置未完成: {err}"), Some(api_key));
                for (id, bin_opt) in [
                    (ComponentId::Codex, &codex_bin),
                    (ComponentId::Claude, &claude_bin),
                    (ComponentId::Agy, &agy_bin),
                    (ComponentId::Grok, &grok_bin),
                ] {
                    if bin_opt.is_some() {
                        self.update_row(id, StepStatus::Failed, "配置写入失败");
                    }
                }
                false
            }
        };

        // 阶段 3：Orca 四端就绪度校验 + 一次性探针窗口 + 并发多模型真实验收
        if config_seeded {
            let installed_clis: Vec<ComponentId> = [
                (ComponentId::Codex, codex_bin.is_some()),
                (ComponentId::Claude, claude_bin.is_some()),
                (ComponentId::Agy, agy_bin.is_some()),
                (ComponentId::Grok, grok_bin.is_some()),
            ]
            .into_iter()
            .filter_map(|(id, ok)| ok.then_some(id))
            .collect();

            let codex_specs = Self::effective_probe_specs(&plan.codex);
            let claude_specs = Self::effective_probe_specs(&plan.claude);
            let agy_specs = Self::effective_probe_specs(&plan.agy);
            let grok_specs = Self::effective_probe_specs(&plan.grok);
            let expected_codex_models: Vec<String> =
                codex_specs.iter().map(|s| s.id.clone()).collect();

            // 3A-0. 关 1（Orca 新壳第一顺位入口一致）+ 关 2（官方完整包与 Codex Daemon 预检）
            for (id, bin_slot) in [
                (ComponentId::Codex, &mut codex_bin),
                (ComponentId::Claude, &mut claude_bin),
                (ComponentId::Agy, &mut agy_bin),
                (ComponentId::Grok, &mut grok_bin),
            ] {
                let Some(initial_bin_path) = bin_slot.clone() else {
                    continue;
                };
                let bin_path = initial_bin_path.as_path();
                let (mut gate1, resolved_opt) = verify::verify_gate1_shell_entry(id, bin_path, &home);
                let resolved_display = resolved_opt
                    .as_deref()
                    .unwrap_or(bin_path)
                    .display()
                    .to_string();
                self.set_component_telemetry(id, None, None, Some(resolved_display), None);
                if !gate1.ok && has_doctor {
                    let g1_err = gate1.message.clone().unwrap_or_else(|| "入口 PATH 遮蔽".into());
                    self.log.write_stage(
                        "WARN",
                        "gate1.path_shadow",
                        format!("{} 关 1 入口一致性未通过: {g1_err}", id.title()),
                        Some(api_key),
                    );
                    let fault = self
                        .build_fault_context(
                            id,
                            "gate1_entry",
                            format!("消除外部旧版 PATH 遮蔽，使新终端/Orca 第一顺位命中官方 {}", id.title()),
                            vec![format!("模拟用户新壳解析 {} 第一顺位命中 {}", id.as_str(), bin_path.display())],
                            g1_err,
                            None,
                            None,
                            &bin_dir,
                            &home,
                        )
                        .await;
                    let bin_c = bin_path.to_path_buf();
                    let home_c = home.clone();
                    if let Ok((re_gate, re_path)) = doctor::repair_with_ai_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        &doctor_candidates,
                        None,
                        &self.log,
                        || self.progress_briefs(),
                        |r, max| {
                            self.update_row(
                                id,
                                StepStatus::Healing,
                                format!("正在处理旧版 PATH 遮蔽 ({r}/{max})..."),
                            );
                        },
                        |_| {
                            let b_i = bin_c.clone();
                            let h_i = home_c.clone();
                            async move {
                                let (g, p) = verify::verify_gate1_shell_entry(id, &b_i, &h_i);
                                if g.ok {
                                    Ok((g, p))
                                } else {
                                    Err(g.message.unwrap_or_else(|| "入口仍被遮蔽".into()))
                                }
                            }
                        },
                    )
                    .await
                    {
                        gate1 = InstallGateReport {
                            healed_by_ai: Some(true),
                            code: gate1.code.clone(),
                            ..re_gate
                        };
                        if let Some(rp) = re_path {
                            self.set_component_telemetry(
                                id,
                                None,
                                None,
                                Some(rp.display().to_string()),
                                None,
                            );
                        }
                    }
                }
                self.record_component_gate(id, gate1);

                let mut gate2 = verify::verify_gate2_integrity_and_daemon(id, bin_path).await;
                if !gate2.ok && has_doctor {
                    let g2_err = gate2.message.clone().unwrap_or_else(|| "完整包校验失败".into());
                    self.log.write_stage(
                        "WARN",
                        "gate2.integrity",
                        format!("{} 关 2 安装形态/Daemon 预检未通过: {g2_err}", id.title()),
                        Some(api_key),
                    );
                    let fault = self
                        .build_fault_context(
                            id,
                            "gate2_integrity",
                            format!("修复 {} 官方完整包结构或后台 Daemon 异常，使其通过完整性预检", id.title()),
                            vec![format!("{} 通过完整包结构与可执行预检，不报 no complete local package", id.title())],
                            g2_err,
                            None,
                            None,
                            &bin_dir,
                            &home,
                        )
                        .await;
                    let bin_c = bin_path.to_path_buf();
                    let bd_c = bin_dir.clone();
                    let home_c = home.clone();
                    let _doc_guard = self.auto_doctor_gate.lock().await;
                    if let Ok((re_gate, re_resolved)) = doctor::repair_with_ai_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        &doctor_candidates,
                        Some(id),
                        &self.log,
                        || self.progress_briefs(),
                        |r, max| {
                            self.update_row(
                                id,
                                StepStatus::Healing,
                                format!("正在修复完整包与服务异常 ({r}/{max})..."),
                            );
                        },
                        |_| {
                            let b_i = bin_c.clone();
                            let bd_i = bd_c.clone();
                            let home_i = home_c.clone();
                            async move {
                                let resolved = self
                                    .resolve_active_cli_after_repair(
                                        id,
                                        &bd_i,
                                        &home_i,
                                        Some(b_i.as_path()),
                                    )
                                    .await;
                                let target_bin = resolved
                                    .as_ref()
                                    .map(|r| r.binary_path.as_path())
                                    .unwrap_or(b_i.as_path());
                                let g = verify::verify_gate2_integrity_and_daemon(id, target_bin).await;
                                if g.ok {
                                    Ok((g, resolved))
                                } else {
                                    Err(g.message.unwrap_or_else(|| "完整包预检仍未通过".into()))
                                }
                            }
                        },
                    )
                    .await
                    {
                        if let Some(res) = re_resolved {
                            *bin_slot = Some(res.binary_path.clone());
                            self.record_path(id, res.binary_path.clone());
                            self.set_component_telemetry(
                                id,
                                None,
                                Some(res.install_method),
                                Some(res.binary_path.display().to_string()),
                                None,
                            );
                            if let Some(ver) = res.version {
                                self.update_row_with_version(
                                    id,
                                    StepStatus::Installing,
                                    Some(ver),
                                    "已修复完整包，继续验收...",
                                );
                            }
                        }
                        gate2 = InstallGateReport {
                            healed_by_ai: Some(true),
                            code: gate2.code.clone(),
                            ..re_gate
                        };
                    }
                }
                self.record_component_gate(id, gate2);
            }

            // 3A. 关 3（配置清洁与宿主环境变量冲突校验，异常时触发 AI 自愈）
            if !installed_clis.is_empty() {
                let resolved_cli_bins: Vec<(ComponentId, PathBuf)> = [
                    (ComponentId::Codex, codex_bin.as_ref()),
                    (ComponentId::Claude, claude_bin.as_ref()),
                    (ComponentId::Agy, agy_bin.as_ref()),
                    (ComponentId::Grok, grok_bin.as_ref()),
                ]
                .into_iter()
                .filter_map(|(id, p)| p.map(|pb| (id, pb.clone())))
                .collect();
                match verify::verify_orca_cli_readiness(
                    &bin_dir,
                    &home,
                    &installed_clis,
                    &resolved_cli_bins,
                    &expected_codex_models,
                    &selection.claude_tiers,
                    selection.codex_remote_catalog_url.as_deref(),
                    selection.claude_gateway_discovery_enabled,
                ) {
                    Ok(warnings) => {
                        let has_env_warn = !warnings.is_empty();
                        for &cid in &installed_clis {
                            self.record_component_gate(
                                cid,
                                InstallGateReport {
                                    gate: "config".into(),
                                    ok: true,
                                    healed_by_ai: None,
                                    code: has_env_warn.then(|| "gate3_env_shadowed".into()),
                                    message: Some(if has_env_warn {
                                        "配置清洁（检测到宿主环境变量提醒）".into()
                                    } else {
                                        "配置清洁".into()
                                    }),
                                },
                            );
                        }
                        for warn in warnings {
                            self.log.record(format!("[环境提醒] {warn}"), Some(api_key));
                        }
                    }
                    Err(readiness_err) => {
                        self.log.record(
                            format!("[配置校验异常] {readiness_err}"),
                            Some(api_key),
                        );
                        if has_doctor {
                            let primary_cli = Self::infer_readiness_error_component(
                                &readiness_err,
                                &installed_clis,
                            );
                            let fault = self
                                .build_fault_context(
                                    primary_cli,
                                    "verify_readiness",
                                    "修复 Orca 启动 PATH 优先级或已授权 CLI 持久化配置残留冲突，使配置清洁度校验通过".into(),
                                    vec![
                                        "Orca 启动 PATH 首位解析到受管目录中的各 CLI 可执行文件".into(),
                                        "Claude settings.json 无 ANTHROPIC_MODEL / ANTHROPIC_API_KEY / ANTHROPIC_SMALL_FAST_MODEL 等冲突键".into(),
                                        "Codex config.toml 含 [model_providers.OpenAI]（base_url 含 /v1、requires_openai_auth=false、experimental_bearer_token 非空、http_headers 含非空 x-openai-actor-authorization）与 [features].image_generation=true；Antigravity config.json 合法且指向 Token Matrix 网关；严禁配置全局 OPENAI_API_KEY 或修改 .system/imagegen".into(),
                                    ],
                                    readiness_err,
                                    None,
                                    None,
                                    &bin_dir,
                                    &home,
                                )
                                .await;
                            let bd_c = bin_dir.clone();
                            let home_c = home.clone();
                            let clis_c = installed_clis.clone();
                            let resolved_c = resolved_cli_bins.clone();
                            let codex_m_c = expected_codex_models.clone();
                            let tiers_c = selection.claude_tiers.clone();
                            let remote_cat_c = selection.codex_remote_catalog_url.clone();
                            let claude_disc_c = selection.claude_gateway_discovery_enabled;
                            if let Ok(warnings) = doctor::repair_with_ai_loop(
                                &self.bundle,
                                fault,
                                api_key,
                                &doctor_candidates,
                                None,
                                &self.log,
                                || self.progress_briefs(),
                                |r, max| {
                                    self.update_row(
                                        primary_cli,
                                        StepStatus::Healing,
                                        format!("正在自动修复配置冲突 ({r}/{max})..."),
                                    );
                                },
                                |_| {
                                    let bd_i = bd_c.clone();
                                    let home_i = home_c.clone();
                                    let clis_i = clis_c.clone();
                                    let rb_i = resolved_c.clone();
                                    let cm_i = codex_m_c.clone();
                                    let t_i = tiers_c.clone();
                                    let rc_i = remote_cat_c.clone();
                                    async move {
                                        verify::verify_orca_cli_readiness(
                                            &bd_i,
                                            &home_i,
                                            &clis_i,
                                            &rb_i,
                                            &cm_i,
                                            &t_i,
                                            rc_i.as_deref(),
                                            claude_disc_c,
                                        )
                                    }
                                },
                            )
                            .await
                            {
                                for &cid in &installed_clis {
                                    self.record_component_gate(
                                        cid,
                                        InstallGateReport {
                                            gate: "config".into(),
                                            ok: true,
                                            healed_by_ai: Some(true),
                                            code: Some("gate3_config_conflict".into()),
                                            message: Some("AI 修复后配置清洁".into()),
                                        },
                                    );
                                }
                                for warn in warnings {
                                    self.log.record(format!("[环境提醒] {warn}"), Some(api_key));
                                }
                            } else {
                                for &cid in &installed_clis {
                                    self.record_component_gate(
                                        cid,
                                        InstallGateReport {
                                            gate: "config".into(),
                                            ok: false,
                                            healed_by_ai: None,
                                            code: Some("gate3_config_conflict".into()),
                                            message: Some("配置校验未通过".into()),
                                        },
                                    );
                                }
                            }
                        } else {
                            for &cid in &installed_clis {
                                self.record_component_gate(
                                    cid,
                                    InstallGateReport {
                                        gate: "config".into(),
                                        ok: false,
                                        healed_by_ai: None,
                                        code: Some("gate3_config_conflict".into()),
                                        message: Some("配置校验未通过".into()),
                                    },
                                );
                            }
                        }
                    }
                }
            }

            // 3B. 懒开启或自动续期安装免扣探针窗口；若无免扣窗口（如未充够 ¥10、官网不可达或已耗尽终身免扣额度），
            // 自动降级为每端仅验收 1 个轻量主模型，避免老用户重装时全测多模型产生不必要消耗。
            let probe_nonce_owned = self.ensure_probe_window_active().await;
            let probe_nonce = probe_nonce_owned.as_deref();
            let (codex_specs, claude_specs, agy_specs, grok_specs) = if probe_nonce.is_some() {
                (codex_specs, claude_specs, agy_specs, grok_specs)
            } else {
                self.log.write_stage(
                    "INFO",
                    "probe.window",
                    "当前未启用免扣探针窗口，每端仅验收 1 个轻量主模型以降低用量消耗",
                    Some(api_key),
                );
                (
                    Self::lightweight_probe_specs(&codex_specs),
                    Self::lightweight_probe_specs(&claude_specs),
                    Self::lightweight_probe_specs(&agy_specs),
                    Self::lightweight_probe_specs(&grok_specs),
                )
            };

            for (id, bin_opt) in [
                (ComponentId::Codex, &codex_bin),
                (ComponentId::Claude, &claude_bin),
                (ComponentId::Agy, &agy_bin),
                (ComponentId::Grok, &grok_bin),
            ] {
                if bin_opt.is_some() {
                    self.update_row(id, StepStatus::Verifying, "正在验收主要模型...");
                }
            }

            // 3C. 四端并发验收，每端内部按顺序逐一验收精选主模型（免扣窗口内全测旗舰/日常/普通，否则仅测 1 个轻量模型）
            let (r_codex, r_claude, r_agy, r_grok) = tokio::join!(
                async {
                    match codex_bin.as_deref() {
                        Some(bin) => Some(
                            self.probe_cli_models_seq(
                                ComponentId::Codex,
                                bin,
                                api_key,
                                &codex_specs,
                                &home,
                                probe_nonce,
                            )
                            .await,
                        ),
                        None => None,
                    }
                },
                async {
                    match claude_bin.as_deref() {
                        Some(bin) => Some(
                            self.probe_cli_models_seq(
                                ComponentId::Claude,
                                bin,
                                api_key,
                                &claude_specs,
                                &home,
                                probe_nonce,
                            )
                            .await,
                        ),
                        None => None,
                    }
                },
                async {
                    match agy_bin.as_deref() {
                        Some(bin) => Some(
                            self.probe_cli_models_seq(
                                ComponentId::Agy,
                                bin,
                                api_key,
                                &agy_specs,
                                &home,
                                probe_nonce,
                            )
                            .await,
                        ),
                        None => None,
                    }
                },
                async {
                    match grok_bin.as_deref() {
                        Some(bin) => Some(
                            self.probe_cli_models_seq(
                                ComponentId::Grok,
                                bin,
                                api_key,
                                &grok_specs,
                                &home,
                                probe_nonce,
                            )
                            .await,
                        ),
                        None => None,
                    }
                },
            );

            // 3D. 如有任一主模型失败，触发 AI 多轮排障并仅复测失败模型，最终汇总状态
            let probe_items: [(
                ComponentId,
                Option<&std::path::Path>,
                &[ProbeModelSpec],
                Option<Vec<ModelProbeResult>>,
            ); 4] = [
                (ComponentId::Codex, codex_bin.as_deref(), &codex_specs, r_codex),
                (ComponentId::Claude, claude_bin.as_deref(), &claude_specs, r_claude),
                (ComponentId::Agy, agy_bin.as_deref(), &agy_specs, r_agy),
                (ComponentId::Grok, grok_bin.as_deref(), &grok_specs, r_grok),
            ];

            for (id, bin_opt, specs, maybe_results) in probe_items {
                let Some(mut results) = maybe_results else {
                    continue;
                };
                let mut active_bin_opt: Option<PathBuf> = bin_opt.map(std::path::Path::to_path_buf);
                let mut failed_specs: Vec<ProbeModelSpec> = specs
                    .iter()
                    .filter(|sp| {
                        results
                            .iter()
                            .find(|r| r.model.eq_ignore_ascii_case(&sp.id))
                            .is_none_or(|r| !r.ok)
                    })
                    .cloned()
                    .collect();

                let failed_results: Vec<&ModelProbeResult> =
                    results.iter().filter(|r| !r.ok).collect();
                let all_upstream_non_local = !failed_results.is_empty()
                    && failed_results.iter().all(|r| {
                        r.error
                            .as_deref()
                            .is_some_and(verify::is_upstream_non_local_error_text)
                    });
                if all_upstream_non_local {
                    self.log.write_stage(
                        "WARN",
                        "verify.probe",
                        format!(
                            "[跳过 AI 自愈] {} 失败原因为云端通道/上游异常，非本机环境问题，跳过本机排障",
                            id.title()
                        ),
                        Some(api_key),
                    );
                }

                // 3D-0. 确定性自升级快速通道：若复用旧版 CLI 被上游模型接口明确拒收（如 Claude 400
                // "does not support this model; version X.Y.Z or newer is required" 或旧版 agy 缺模型/卡 OAuth），
                // 且内置清单版本满足要求，跳过数分钟的 AI 兜底直接下载安装受管官方新版并复测失败模型（0 AI 消耗）。
                let mut healed_deterministically = false;
                if !failed_specs.is_empty() && !all_upstream_non_local {
                    if let Some(cur_bin) = active_bin_opt.as_deref() {
                        if let Some(upgraded) = self
                            .try_deterministic_cli_upgrade_on_probe_failure(
                                id,
                                cur_bin,
                                &failed_results,
                                &home,
                                api_key,
                            )
                            .await
                        {
                            let reprobed = self
                                .probe_cli_models_seq(
                                    id,
                                    &upgraded.binary_path,
                                    api_key,
                                    &failed_specs,
                                    &home,
                                    probe_nonce,
                                )
                                .await;
                            for fixed in reprobed {
                                if let Some(slot) = results
                                    .iter_mut()
                                    .find(|r| r.model.eq_ignore_ascii_case(&fixed.model))
                                {
                                    *slot = fixed;
                                } else {
                                    results.push(fixed);
                                }
                            }
                            active_bin_opt = Some(upgraded.binary_path.clone());
                            self.record_path(id, upgraded.binary_path.clone());
                            self.set_component_telemetry(
                                id,
                                Some("upgraded"),
                                Some(upgraded.install_method),
                                Some(upgraded.binary_path.display().to_string()),
                                None,
                            );
                            let (g1, _) = verify::verify_gate1_shell_entry(
                                id,
                                &upgraded.binary_path,
                                &home,
                            );
                            self.record_component_gate(id, g1);
                            let g2 = verify::verify_gate2_integrity_and_daemon(
                                id,
                                &upgraded.binary_path,
                            )
                            .await;
                            self.record_component_gate(id, g2);
                            self.update_row_with_version(
                                id,
                                StepStatus::Verifying,
                                Some(upgraded.version),
                                "已自动升级新版，汇总验收结果...",
                            );
                            failed_specs = specs
                                .iter()
                                .filter(|sp| {
                                    results
                                        .iter()
                                        .find(|r| r.model.eq_ignore_ascii_case(&sp.id))
                                        .is_none_or(|r| !r.ok)
                                })
                                .cloned()
                                .collect();
                            if failed_specs.is_empty() {
                                healed_deterministically = true;
                            }
                        }
                    }
                }

                let mut ai_healed_probe = false;
                if !failed_specs.is_empty() && has_doctor && !all_upstream_non_local {
                    if let Some(bin_path) = active_bin_opt.as_deref() {
                        let cfg_dirs = ccswitch::resolve_ccswitch_config_dir_overrides(&home);
                        let cfg_hint = match id {
                            ComponentId::Codex => cfg_dirs.codex_dir.join("config.toml"),
                            ComponentId::Claude => cfg_dirs.claude_dir.join("settings.json"),
                            ComponentId::Agy => cfg_dirs.agy_config_dir.join("config.json"),
                            ComponentId::Grok => cfg_dirs.grok_dir.join("config.toml"),
                            _ => home.clone(),
                        };
                        let failed_desc = results
                            .iter()
                            .filter(|r| !r.ok)
                            .map(|r| {
                                format!(
                                    "{}({})",
                                    r.model,
                                    r.error.as_deref().unwrap_or("验证失败")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("；");
                        let fault = self
                            .build_fault_context(
                                id,
                                "verify_probe",
                                format!(
                                    "排查并修复本机阻碍 {} 验收主模型（{}）的环境/配置/运行库问题",
                                    id.title(),
                                    failed_specs
                                        .iter()
                                        .map(|s| s.id.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ),
                                vec![
                                    format!(
                                        "{} 配置文件 {} 有效且指向 Token Matrix 网关，无冲突残留键",
                                        id.title(),
                                        cfg_hint.display()
                                    ),
                                    format!(
                                        "独立探针调用 {} 全部失败主模型均可通过真实口令校验",
                                        id.title()
                                    ),
                                ],
                                failed_desc,
                                Some(bin_path.to_path_buf()),
                                self.bundle
                                    .manifest
                                    .components
                                    .get(&id)
                                    .map(|m| m.sha256.clone()),
                                &bin_dir,
                                &home,
                            )
                            .await;
                        let bin_owned = bin_path.to_path_buf();
                        let bd_c = bin_dir.clone();
                        let home_c = home.clone();
                        let key_c = api_key.to_owned();
                        let failed_c = failed_specs.clone();
                        let nonce_owned = self.active_probe_nonce();
                        let mut healed_resolved_cli: Option<ResolvedCliBinary> = None;

                        let _doc_guard = self.auto_doctor_gate.lock().await;
                        if let Ok((reprobed, resolved_opt)) = doctor::repair_with_ai_loop(
                            &self.bundle,
                            fault,
                            api_key,
                            &doctor_candidates,
                            None,
                            &self.log,
                            || self.progress_briefs(),
                            |r, max| {
                                self.update_row(
                                    id,
                                    StepStatus::Healing,
                                    format!("正在自动处理模型验收异常 ({r}/{max})..."),
                                );
                            },
                            |_| {
                                let bin_p = bin_owned.clone();
                                let bd_i = bd_c.clone();
                                let hc = home_c.clone();
                                let kc = key_c.clone();
                                let fs_c = failed_c.clone();
                                let n_c = nonce_owned.clone();
                                async move {
                                    // 每轮复验动态重解析当前生效的 CLI 二进制（受管目录 + Shell PATH 首命中），
                                    // 防止 AI 非 root 装出新版并置顶 PATH 后复验仍死调启动前的旧二进制。
                                    let resolved = self
                                        .resolve_active_cli_after_repair(
                                            id,
                                            &bd_i,
                                            &hc,
                                            Some(bin_p.as_path()),
                                        )
                                        .await;
                                    let target_bin = resolved
                                        .as_ref()
                                        .map(|r| r.binary_path.as_path())
                                        .unwrap_or(bin_p.as_path());
                                    let re = self
                                        .probe_cli_models_seq(
                                            id,
                                            target_bin,
                                            &kc,
                                            &fs_c,
                                            &hc,
                                            n_c.as_deref(),
                                        )
                                        .await;
                                    let still_bad: Vec<String> = re
                                        .iter()
                                        .filter(|r| !r.ok)
                                        .map(|r| {
                                            format!(
                                                "{}: {}",
                                                r.model,
                                                r.error.as_deref().unwrap_or("验证失败")
                                            )
                                        })
                                        .collect();
                                    if still_bad.is_empty() {
                                        Ok((re, resolved))
                                    } else {
                                        Err(still_bad.join("；"))
                                    }
                                }
                            },
                        )
                        .await
                        {
                            drop(_doc_guard);
                            for fixed in reprobed {
                                if let Some(slot) = results
                                    .iter_mut()
                                    .find(|r| r.model.eq_ignore_ascii_case(&fixed.model))
                                {
                                    *slot = fixed;
                                } else {
                                    results.push(fixed);
                                }
                            }
                            ai_healed_probe = true;
                            if let Some(resolved) = resolved_opt {
                                if !Self::same_binary_path(&resolved.binary_path, &bin_owned) {
                                    self.log.record(
                                        format!(
                                            "[自愈重解析] {} 复验已切换至生效二进制 v{} ({}): {}",
                                            id.title(),
                                            resolved.version.as_deref().unwrap_or("unknown"),
                                            resolved.install_method,
                                            resolved.binary_path.display()
                                        ),
                                        Some(api_key),
                                    );
                                }
                                healed_resolved_cli = Some(resolved);
                            }
                        } else {
                            drop(_doc_guard);
                        }

                        if let Some(resolved) = healed_resolved_cli {
                            let total_now = results.len();
                            let ok_now = results.iter().filter(|r| r.ok).count();
                            if total_now > 0 && ok_now == total_now {
                                self.update_row_probes(id, results.clone());
                                self.sync_cli_metadata_after_repair(
                                    id,
                                    &resolved,
                                    &home,
                                    ok_now,
                                    total_now,
                                    true,
                                    false,
                                )
                                .await;
                                continue;
                            }
                        }
                    }
                }

                self.update_row_probes(id, results.clone());
                let total = results.len();
                let ok_count = results.iter().filter(|r| r.ok).count();
                let probe_healed =
                    ai_healed_probe && !healed_deterministically && total > 0 && ok_count == total;
                self.record_component_gate(
                    id,
                    InstallGateReport {
                        gate: "probe".into(),
                        ok: total > 0 && ok_count == total,
                        healed_by_ai: probe_healed.then_some(true),
                        code: if total > 0 && ok_count == total && !probe_healed {
                            None
                        } else {
                            Some("gate4_model_probe".into())
                        },
                        message: Some(format!("{ok_count}/{total} 主模型通过")),
                    },
                );
                if total > 0 && ok_count == total {
                    self.update_row(
                        id,
                        StepStatus::Ready,
                        format!("已就绪 · 已验收 {ok_count}/{total} 个主要模型"),
                    );
                } else {
                    let failed_names: Vec<&str> = results
                        .iter()
                        .filter(|r| !r.ok)
                        .map(|r| r.model.as_str())
                        .collect();
                    let probe_sub_limited = results.iter().filter(|r| !r.ok).any(|r| {
                        r.error
                            .as_deref()
                            .is_some_and(models::is_subscription_quota_limited_text)
                    });
                    let probe_quota_exhausted = !probe_sub_limited
                        && results
                            .iter()
                            .filter(|r| !r.ok)
                            .any(|r| r.error.as_deref().is_some_and(models::is_quota_exhausted_text));
                    let probe_billing_blocked = probe_sub_limited || probe_quota_exhausted;
                    if probe_sub_limited {
                        self.set_needs_recharge_with_action(
                            models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.to_owned(),
                            Some(auth::SUBSCRIPTION_INSTALLER_PATH.to_owned()),
                        );
                    } else if probe_quota_exhausted {
                        self.set_needs_recharge(true);
                    }
                    let failed_summary = results
                        .iter()
                        .filter(|r| !r.ok)
                        .map(|r| {
                            format!(
                                "{}({})",
                                r.model,
                                r.error.as_deref().unwrap_or("连接检查未通过")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("；");
                    if !probe_billing_blocked {
                        self.log.record_task_summary(
                            DoctorTaskRecord {
                                component: id.as_str().to_owned(),
                                stage: "verify_probe".into(),
                                deterministic_error: failed_summary.clone(),
                                doctor_triggered: has_doctor,
                                doctor_engine: None,
                                engine_source: None,
                                trigger_code: Some("gate4_model_probe".into()),
                                post_verify_passed: Some(false),
                                doctor_model: plan.primary_doctor_model().map(str::to_owned),
                                outcome: "probe_failed".into(),
                                rounds: 0,
                                exit_code: None,
                                elapsed_ms: results.iter().map(|r| r.elapsed_ms).sum(),
                                summary: failed_summary.clone(),
                            },
                            Some(api_key),
                        );
                    }
                    self.update_row(
                        id,
                        StepStatus::Failed,
                        if probe_sub_limited {
                            models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into()
                        } else if probe_quota_exhausted {
                            "当前模型钱包余额不足，充值后自动继续验证".into()
                        } else if failed_names.is_empty() {
                            "模型验收未通过".into()
                        } else {
                            format!("模型验收未通过: {}", failed_names.join("、"))
                        },
                    );
                    self.log.record(
                        format!("[验证提示] {} 验收未通过: {failed_summary}", id.title()),
                        Some(api_key),
                    );
                }

            }

        }

        // 阶段 4（最后）：安装必装 Orca 桌面工作台（直接复用阶段 0 并行下载的安装包，异常不影响前面已就绪的 CLI 与 CC Switch）
        let orca_exe = self
            .install_preloaded_desktop(
                ComponentId::Orca,
                pre_orca,
                &bin_dir,
                &home,
                api_key,
                &doctor_candidates,
            )
            .await;

        // 阶段 4B：Orca 就绪后顺手安装 Token Matrix 钱包插件并落盘一次性只读交接凭据（静默 best-effort，不阻断装机）
        if let Some(exe_path) = &orca_exe {
            let orca_floor = self.effective_desktop_floor(ComponentId::Orca);
            let orca_ver = match desktop::inspect_installed_desktop(ComponentId::Orca, &orca_floor) {
                DesktopInspection::Satisfied(app)
                | DesktopInspection::NeedsUpgrade { app, .. } => {
                    app.version.map(|v| v.to_string()).or(app.raw_version)
                }
                DesktopInspection::Missing => self
                    .bundle
                    .manifest
                    .components
                    .get(&ComponentId::Orca)
                    .map(|c| c.version.clone()),
            };
            let _ = self
                .setup_orca_wallet_plugin_and_watch(
                    &home,
                    Some(exe_path.as_path()),
                    orca_ver.as_deref(),
                    api_key,
                    false,
                )
                .await;
        }

        Ok(())
    }

    fn progress_briefs(&self) -> Vec<ComponentProgressBrief> {
        let guard = self.state.lock().unwrap();
        PIPELINE_ORDER
            .iter()
            .filter_map(|id| guard.rows.get(id))
            .map(|row| {
                let st = match row.status {
                    StepStatus::Pending => "pending",
                    StepStatus::Downloading => "downloading",
                    StepStatus::Installing => "installing",
                    StepStatus::Healing => "healing",
                    StepStatus::Verifying => "verifying",
                    StepStatus::Ready => "ready",
                    StepStatus::Skipped => "skipped",
                    StepStatus::Failed => "failed",
                };
                ComponentProgressBrief {
                    id: row.id.as_str().to_owned(),
                    title: row.title.to_owned(),
                    status: st.to_owned(),
                    version: row.version.clone(),
                    selected_model: row.selected_model.clone(),
                    install_path: row.install_path.clone(),
                    detail: row.detail.clone(),
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_fault_context(
        &self,
        id: ComponentId,
        stage: &'static str,
        goal: String,
        acceptance_criteria: Vec<String>,
        deterministic_error: String,
        offline_artifact_path: Option<PathBuf>,
        expected_sha256: Option<String>,
        bin_dir: &std::path::Path,
        home_dir: &std::path::Path,
    ) -> FaultContext {
        let probe_nonce = self.ensure_probe_window_active().await;
        FaultContext {
            component: id,
            component_title: id.title(),
            stage,
            goal,
            acceptance_criteria,
            deterministic_error,
            offline_artifact_path,
            expected_sha256,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: bin_dir.to_path_buf(),
            home_dir: home_dir.to_path_buf(),
            log_file_path: self.log.log_file_path().map(PathBuf::from),
            recent_log_file: "recent-install.log".into(),
            install_progress: self.progress_briefs(),
            round: 1,
            max_rounds: MAX_REPAIR_ROUNDS,
            previous_attempts: Vec::new(),
            skill_markdown: None,
            image_paths: Vec::new(),
            interactive: false,
            outcome_file: doctor::REPAIR_OUTCOME_FILE.into(),
            conversation: Vec::new(),
            user_notes: Vec::new(),
            prior_steps_summary: Vec::new(),
            probe_nonce,
        }
    }

    async fn init_probe_window_context(
        &self,
        site_root: &str,
        api_key: &str,
        models: Vec<String>,
    ) {
        self.set_active_probe_nonce(None);
        let mut guard = self.probe_window_mgr.lock().await;
        *guard = Some(ProbeWindowGuardState {
            site_root: site_root.to_owned(),
            api_key: api_key.to_owned(),
            models,
            attempted_start: false,
            session: None,
            last_renewed_at: None,
        });
    }

    async fn ensure_probe_window_active(&self) -> Option<String> {
        let mut guard = self.probe_window_mgr.lock().await;
        let Some(ctx) = guard.as_mut() else {
            return self.active_probe_nonce();
        };
        if !ctx.attempted_start {
            ctx.attempted_start = true;
            let session = site_config::start_probe_window(
                &ctx.site_root,
                &ctx.api_key,
                &ctx.models,
                &self.log,
            )
            .await;
            let nonce = session.as_ref().map(|s| s.nonce.clone());
            self.set_active_probe_nonce(nonce.clone());
            if session.is_some() {
                ctx.last_renewed_at = Some(std::time::Instant::now());
            }
            ctx.session = session;
            return nonce;
        }
        if let Some(session) = ctx.session.as_mut() {
            let needs_renew = ctx
                .last_renewed_at
                .is_none_or(|t| t.elapsed() >= PROBE_WINDOW_RENEW_INTERVAL);
            if needs_renew {
                if let Some(new_exp) = site_config::extend_probe_window(
                    &ctx.site_root,
                    &ctx.api_key,
                    &session.session_id,
                    &self.log,
                )
                .await
                {
                    if new_exp.is_some() {
                        session.expires_at = new_exp;
                    }
                    ctx.last_renewed_at = Some(std::time::Instant::now());
                }
            }
            return Some(session.nonce.clone());
        }
        None
    }

    async fn close_probe_window_context(&self) {
        self.set_active_probe_nonce(None);
        let taken = self.probe_window_mgr.lock().await.take();
        if let Some(ctx) = taken {
            if let Some(session) = ctx.session {
                let _ = site_config::finish_probe_window(
                    &ctx.site_root,
                    &ctx.api_key,
                    &session.session_id,
                    &self.log,
                )
                .await;
            }
        }
    }

    fn active_probe_nonce(&self) -> Option<String> {
        self.state.lock().unwrap().active_probe_nonce.clone()
    }

    fn set_active_probe_nonce(&self, nonce: Option<String>) {
        self.state.lock().unwrap().active_probe_nonce = nonce;
    }

    /// 无免扣探针窗口时，从主模型列表中挑出 1 个成本最低的轻量/日常模型用于连通验收，
    /// 避免老用户重装或未达免扣门槛时对全部 9 个含旗舰模型计费。
    fn lightweight_probe_specs(specs: &[ProbeModelSpec]) -> Vec<ProbeModelSpec> {
        if specs.len() <= 1 {
            return specs.to_vec();
        }
        const CHEAP_TIER_ORDER: &[&str] = &["轻量", "低成本", "普通", "日常", "主力"];
        for tier_kw in CHEAP_TIER_ORDER {
            if let Some(found) = specs.iter().find(|s| s.tier.contains(tier_kw)) {
                return vec![found.clone()];
            }
        }
        // 兜底优先取列表末尾（通常按 旗舰 -> 日常 -> 轻量 排列）
        specs.last().cloned().into_iter().collect()
    }

    /// 根据关 3（就绪度校验）报错文本定位对应的 CLI 组件，避免错误归因到无关组件。
    fn infer_readiness_error_component(
        err: &str,
        installed_clis: &[ComponentId],
    ) -> ComponentId {
        let lower = err.to_ascii_lowercase();
        let pick_if_installed = |target: ComponentId| -> Option<ComponentId> {
            installed_clis.iter().copied().find(|&c| c == target)
        };
        if lower.contains("claude") || lower.contains("anthropic_") {
            if let Some(c) = pick_if_installed(ComponentId::Claude) {
                return c;
            }
        }
        if lower.contains("antigravity") || lower.contains("agy") || lower.contains(".gemini") {
            if let Some(c) = pick_if_installed(ComponentId::Agy) {
                return c;
            }
        }
        if lower.contains("grok") || lower.contains(".grok") || lower.contains("xai_") {
            if let Some(c) = pick_if_installed(ComponentId::Grok) {
                return c;
            }
        }
        if lower.contains("codex") || lower.contains(".codex") {
            if let Some(c) = pick_if_installed(ComponentId::Codex) {
                return c;
            }
        }
        installed_clis.first().copied().unwrap_or(ComponentId::Codex)
    }

    fn collect_install_window_models(
        plan: &ModelPlan,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> Vec<String> {
        const MAX_WINDOW_MODELS: usize = 20;
        let mut out: Vec<String> = Vec::new();
        let mut push_unique = |id: &str| {
            let trimmed = id.trim();
            if !trimmed.is_empty()
                && out.len() < MAX_WINDOW_MODELS
                && !out.iter().any(|m| m.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_owned());
            }
        };

        for (authorized, agent_plan) in [
            (plan.codex.authorized, &plan.codex),
            (plan.claude.authorized, &plan.claude),
            (plan.agy.authorized, &plan.agy),
            (plan.grok.authorized, &plan.grok),
        ] {
            if !authorized {
                continue;
            }
            for spec in Self::effective_probe_specs(agent_plan) {
                push_unique(&spec.id);
            }
        }

        for cand in doctor_candidates {
            push_unique(&cand.model);
            for fallback in cand.candidate_models.iter().take(2) {
                push_unique(fallback);
            }
        }

        out
    }

    fn effective_probe_specs(plan: &AgentModelPlan) -> Vec<ProbeModelSpec> {
        if !plan.probe_models.is_empty() {
            return plan.probe_models.clone();
        }
        if let Some(pref) = &plan.preferred_model {
            return vec![ProbeModelSpec {
                id: pref.clone(),
                tier: "主模型".into(),
            }];
        }
        Vec::new()
    }

    fn probe_model_ids(plan: &AgentModelPlan) -> Vec<String> {
        Self::effective_probe_specs(plan)
            .into_iter()
            .map(|s| s.id)
            .collect()
    }

    async fn probe_cli_models_seq(
        &self,
        id: ComponentId,
        bin: &std::path::Path,
        api_key: &str,
        specs: &[ProbeModelSpec],
        home: &std::path::Path,
        probe_nonce: Option<&str>,
    ) -> Vec<ModelProbeResult> {
        let mut results: Vec<ModelProbeResult> = Vec::with_capacity(specs.len());
        let total = specs.len();
        for (idx, spec) in specs.iter().enumerate() {
            self.update_row(
                id,
                StepStatus::Verifying,
                format!("正在验收模型 ({}/{total}): {}...", idx + 1, spec.id),
            );
            let probe_res = match verify::probe_agent_connection(
                id,
                bin,
                Some(api_key),
                Some(&spec.id),
                home,
                probe_nonce,
            )
            .await
            {
                Err(first_err) if verify::is_transient_probe_timeout(&first_err) => {
                    self.log.write_stage(
                        "WARN",
                        "verify.probe",
                        format!(
                            "component={} model={} tier={} outcome=timeout_retry elapsedMs={} err={} detail={}",
                            id.as_str(),
                            spec.id,
                            spec.tier,
                            first_err.elapsed_ms,
                            first_err.user_message,
                            first_err.diagnostic_detail
                        ),
                        Some(api_key),
                    );
                    self.update_row(
                        id,
                        StepStatus::Verifying,
                        format!("模型响应较慢，正在重试 ({}/{total}): {}...", idx + 1, spec.id),
                    );
                    verify::probe_agent_connection(
                        id,
                        bin,
                        Some(api_key),
                        Some(&spec.id),
                        home,
                        probe_nonce,
                    )
                    .await
                }
                other => other,
            };

            match probe_res {
                Ok(outcome) => {
                    self.log.write_stage(
                        "INFO",
                        "verify.probe",
                        format!(
                            "component={} model={} tier={} outcome=ok elapsedMs={} stdoutB={} stderrB={}",
                            id.as_str(),
                            spec.id,
                            spec.tier,
                            outcome.elapsed_ms,
                            outcome.stdout_bytes,
                            outcome.stderr_bytes
                        ),
                        Some(api_key),
                    );
                    results.push(ModelProbeResult {
                        model: spec.id.clone(),
                        tier: spec.tier.clone(),
                        ok: true,
                        elapsed_ms: outcome.elapsed_ms,
                        error: None,
                    });
                }
                Err(failure) => {
                    self.log.write_stage(
                        "WARN",
                        "verify.probe",
                        format!(
                            "component={} model={} tier={} outcome=failed elapsedMs={} err={} detail={}",
                            id.as_str(),
                            spec.id,
                            spec.tier,
                            failure.elapsed_ms,
                            failure.user_message,
                            failure.diagnostic_detail
                        ),
                        Some(api_key),
                    );
                    results.push(ModelProbeResult {
                        model: spec.id.clone(),
                        tier: spec.tier.clone(),
                        ok: false,
                        elapsed_ms: failure.elapsed_ms,
                        error: Some(failure.user_message),
                    });
                }
            }
            self.update_row_probes(id, results.clone());
        }
        results
    }

    async fn preload_cli_artifact_with_retries(
        &self,
        id: ComponentId,
        enabled: bool,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
        max_attempts: u32,
    ) -> PreloadedCli {
        let primary_doc_model = doctor_candidates.first().map(|c| c.model.as_str());
        if !enabled {
            return PreloadedCli::Skipped;
        }
        let Some(meta) = self.bundle.manifest.components.get(&id) else {
            let err = format!("清单缺少 {}", id.as_str());
            self.record_component_failure(
                id,
                "download",
                &err,
                primary_doc_model,
                api_key,
                "下载失败",
            );
            return PreloadedCli::Failed;
        };

        // 零流量复用（对齐网关服务端 clientConstraints + 官方完整包完整性）：
        // 若用户官方标准目录（或现行用户 Shell PATH）已安装满足网关版本限制且健康完整（Codex 须具备完整本地包）的版本，
        // 直接 0 字节复用，绝不无故覆盖用户已有健康安装。
        let local_app_data = dirs::data_local_dir();
        let official_bin = cli::official_cli_binary_path(id, home, local_app_data.as_deref());
        let existing_candidates =
            Self::discover_cli_candidates(id, home, local_app_data.as_deref());
        let (min_ver, max_ver) = self.effective_version_bounds(id);

        let mut had_outdated_existing = false;
        for (cand_path, method) in &existing_candidates {
            if let Ok(ver_out) = verify::verify_cli_version(id, cand_path).await {
                match cli::evaluate_cli_reuse(
                    id,
                    cand_path,
                    &ver_out,
                    min_ver.as_deref(),
                    max_ver.as_deref(),
                    method,
                ) {
                    cli::CliReuseDecision::Reuse {
                        binary_path,
                        version,
                        install_method,
                    } => {
                        self.record_path(id, binary_path.clone());
                        self.set_component_telemetry(
                            id,
                            Some("reused"),
                            Some(install_method),
                            Some(binary_path.display().to_string()),
                            Some(0),
                        );
                        self.update_row_with_version(
                            id,
                            StepStatus::Installing,
                            Some(version.clone()),
                            format!("本机已安装 v{version}（直接复用）"),
                        );
                        self.log.record(
                            format!(
                                "复用本机已安装的 {} v{version} ({install_method}): {}",
                                id.title(),
                                binary_path.display()
                            ),
                            Some(api_key),
                        );
                        return PreloadedCli::AlreadyInstalled(binary_path);
                    }
                    cli::CliReuseDecision::NeedsInstall {
                        existing_version,
                        reason,
                    } => {
                        had_outdated_existing = existing_version.is_some();
                        if had_outdated_existing {
                            let mut guard = self.state.lock().unwrap();
                            if let Some(row) = guard.rows.get_mut(&id) {
                                row.installed = false;
                                row.needs_upgrade = true;
                                row.installed_version = existing_version.clone();
                                row.upgrade_reason = Some(reason.clone());
                            }
                        }
                        self.log.record(
                            format!(
                                "[版本升级] {} ({}) 需升级为官方标准版 v{}: {reason}",
                                id.title(),
                                cand_path.display(),
                                meta.version
                            ),
                            Some(api_key),
                        );
                    }
                }
            }
        }
        let migrated_detected = self
            .state
            .lock()
            .unwrap()
            .legacy_migration
            .as_ref()
            .is_some_and(|m| m.detected);
        let planned_action = if migrated_detected {
            "migrated"
        } else if had_outdated_existing {
            "upgraded"
        } else {
            "installed"
        };
        let planned_method = if id == ComponentId::Codex {
            "official_standalone"
        } else {
            "official_native"
        };
        self.set_component_telemetry(id, Some(planned_action), Some(planned_method), None, None);

        let mut last_err = String::new();
        {
            let _dl_permit = self.download_semaphore.acquire().await.ok();
            for attempt in 1..=max_attempts.max(1) {
                self.update_row(
                    id,
                    StepStatus::Downloading,
                    if attempt == 1 {
                        "准备下载...".into()
                    } else {
                        format!("重试下载 ({attempt}/{max_attempts})...")
                    },
                );
                match self
                    .bundle
                    .ensure_artifact(id, self.make_progress_cb(id))
                    .await
                {
                    Ok(src) => {
                        self.update_row(id, StepStatus::Installing, "下载完成，等待安装...");
                        return PreloadedCli::Downloaded(src);
                    }
                    Err(err) => {
                        last_err = err;
                        if attempt < max_attempts {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                1000 * u64::from(attempt),
                            ))
                            .await;
                        }
                    }
                }
            }
        }

        // 确定性下载耗尽后：纯网络流中断/上游超时跳过无效 AI 排障；仅本机权限/锁/代理/证书等环境异常才串行进入 AI 自愈
        if crate::bundle::downloader::is_transient_network_download_error(&last_err) {
            self.log.write_stage(
                "WARN",
                "download.retry",
                format!(
                    "[跳过 AI 自愈] {} 下载失败原因为网络流中断或上游超时（已完成确定性断点续传重试），非本机环境问题，跳过无效 AI 排障",
                    id.title()
                ),
                Some(api_key),
            );
        } else if !doctor_candidates.is_empty() {
            let _doc_guard = self.auto_doctor_gate.lock().await;
            let fault = self
                .build_fault_context(
                    id,
                    "download",
                    format!("排查并修复阻碍下载 {}（含伴随运行库）的本机缓存权限、残留锁或网络代理异常", id.title()),
                    vec![format!("{} 制品及伴随运行库成功通过 SHA-256 校验落盘到本地缓存", id.title())],
                    last_err.clone(),
                    None,
                    Some(meta.sha256.clone()),
                    bin_dir,
                    home,
                )
                .await;
            let healed = doctor::repair_with_ai_loop(
                &self.bundle,
                fault,
                api_key,
                doctor_candidates,
                Some(id),
                &self.log,
                || self.progress_briefs(),
                |r, max| {
                    self.update_row(
                        id,
                        StepStatus::Healing,
                        format!("下载受阻，正在自动处理 ({r}/{max})..."),
                    );
                },
                |_| async {
                    self.bundle
                        .ensure_artifact(id, self.make_progress_cb(id))
                        .await
                },
            )
            .await;
            if let Ok(src) = healed {
                self.update_row(id, StepStatus::Installing, "下载完成，等待安装...");
                return PreloadedCli::Downloaded(src);
            }
        }

        // 若是 Codex 本身下载失败但本机官方目录已有可用完整包版本，兜底复用避免失去首选自愈引擎
        if id == ComponentId::Codex
            && official_bin.is_file()
            && cli::verify_codex_binary_package_integrity(&official_bin).is_ok()
            && verify::verify_cli_version(id, &official_bin).await.is_ok()
        {
            self.log.record(
                format!(
                    "[Codex 兜底] 最新版本下载受阻 ({last_err})，已复用本机现有完整 Codex CLI: {}",
                    official_bin.display()
                ),
                Some(api_key),
            );
            self.record_path(id, official_bin.clone());
            self.update_row(id, StepStatus::Installing, "复用本机已有完整版");
            return PreloadedCli::AlreadyInstalled(official_bin);
        }

        self.record_component_failure(
            id,
            "download",
            &last_err,
            primary_doc_model,
            api_key,
            "下载失败",
        );
        PreloadedCli::Failed
    }

    async fn cross_cli_heal_failed_cli(
        &self,
        id: ComponentId,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> Option<PathBuf> {
        let meta = self.bundle.manifest.components.get(&id)?;
        let local_app = dirs::data_local_dir();
        let expected_bin = cli::official_cli_binary_path(id, home, local_app.as_deref());
        let mut criteria = vec![
            format!("官方标准入口 {} 存在且具备可执行权限", expected_bin.display()),
            format!("{} --version 可正常启动并返回退出码 0", expected_bin.display()),
        ];
        if id == ComponentId::Codex {
            criteria.push("Codex 完整本地包含 codex-package.json 及全部伴生运行库".into());
        }
        let fault = self
            .build_fault_context(
                id,
                "cross_cli_heal",
                format!(
                    "使用当前已安装的其他可用 CLI 排查并修复 {} 的下载/安装异常，使其按官方标准布局完整部署至 {} 并通过校验",
                    id.title(),
                    expected_bin.display()
                ),
                criteria,
                format!("{} 在常规下载/安装阶段失败，现由其他已安装 CLI 接力排障修复", id.title()),
                None,
                Some(meta.sha256.clone()),
                bin_dir,
                home,
            )
            .await;
        self.log.record(
            format!(
                "[跨 CLI 互助] 检测到 {} 安装未完成，将按 Codex -> Claude Code -> Antigravity CLI 顺序调用已安装 CLI 进行自动修复",
                id.title()
            ),
            Some(api_key),
        );
        let fmt_c = meta.format.clone();
        let ver_c = meta.version.clone();
        let target_c = self.bundle.manifest.target.clone();
        let home_c = home.to_path_buf();
        let local_c = local_app.clone();
        let exp_c = expected_bin.clone();
        let healed = doctor::repair_with_ai_loop(
            &self.bundle,
            fault,
            api_key,
            doctor_candidates,
            Some(id),
            &self.log,
            || self.progress_briefs(),
            |r, max| {
                self.update_row(
                    id,
                    StepStatus::Healing,
                    format!("正在借由其他已安装工具自动修复 ({r}/{max})..."),
                );
            },
            |_| {
                let fmt_i = fmt_c.clone();
                let ver_i = ver_c.clone();
                let target_i = target_c.clone();
                let home_i = home_c.clone();
                let local_i = local_c.clone();
                let exp_i = exp_c.clone();
                async move {
                    let pkg_ok = id != ComponentId::Codex
                        || cli::verify_codex_binary_package_integrity(&exp_i).is_ok();
                    if exp_i.is_file()
                        && pkg_ok
                        && verify::verify_cli_version(id, &exp_i).await.is_ok()
                    {
                        return Ok(exp_i);
                    }
                    let src = self
                        .bundle
                        .ensure_artifact(id, self.make_progress_cb(id))
                        .await?;
                    let installed = cli::install_cli_official(
                        id,
                        &src,
                        &fmt_i,
                        &ver_i,
                        &target_i,
                        &home_i,
                        local_i.as_deref(),
                    )?;
                    verify::verify_cli_version(id, &installed.binary_path).await?;
                    Ok(installed.binary_path)
                }
            },
        )
        .await;

        match healed {
            Ok(path) => {
                self.record_path(id, path.clone());
                self.update_row(id, StepStatus::Installing, "已自动修复，等待检查...");
                Some(path)
            }
            Err(err) => {
                self.update_row(id, StepStatus::Failed, "安装失败");
                self.log.record(
                    format!("[跨 CLI 互助未完成] {}: {err}", id.title()),
                    Some(api_key),
                );
                None
            }
        }
    }

    async fn preload_desktop_artifact(
        &self,
        id: ComponentId,
        enabled: bool,
        bin_dir: &std::path::Path,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> PreloadedDesktop {
        let primary_doc_model = doctor_candidates.first().map(|c| c.model.as_str());
        if !enabled {
            return PreloadedDesktop::Skipped;
        }
        let Some(bundled_meta) = self.bundle.manifest.components.get(&id) else {
            let err = format!("清单缺少 {}", id.as_str());
            self.record_component_failure(
                id,
                "download",
                &err,
                primary_doc_model,
                api_key,
                "下载失败",
            );
            return PreloadedDesktop::Failed;
        };

        // 版本策略：
        // - 优先采信网关服务下发的 clientConstraints（若已配置）；
        // - CC Switch 默认使用稳定版基线（minimum_version）；
        // - Orca 主动向国内官网组件清单查询是否存在已验签的更新版本，存在则自动跟进最新版，并升级低于最新版的本机旧 Orca。
        let mut effective_meta = bundled_meta.clone();
        if id == ComponentId::Orca {
            if let Some(newer) = crate::bundle::downloader::resolve_latest_remote_artifact(
                &self.bundle.manifest,
                ComponentId::Orca,
                bundled_meta,
            )
            .await
            {
                self.log.record(
                    format!(
                        "[Orca 最新版] 检测到国内加速源已有更新版本 v{}（内置 v{}），将安装最新版",
                        newer.version, bundled_meta.version
                    ),
                    Some(api_key),
                );
                effective_meta = newer;
            }
            effective_meta.minimum_version = effective_meta.version.clone();
        } else if let (Some(custom_min), _) = self.effective_version_bounds(id) {
            effective_meta.minimum_version = custom_min;
        }
        let version_floor = effective_meta.minimum_version.as_str();

        let upgrading = match desktop::inspect_installed_desktop(id, version_floor) {
            DesktopInspection::Satisfied(existing) => {
                let ver_label = existing
                    .raw_version
                    .clone()
                    .unwrap_or_else(|| effective_meta.version.clone());
                self.record_path(id, existing.executable.clone());
                self.update_row_with_version(
                    id,
                    StepStatus::Ready,
                    Some(ver_label.clone()),
                    "本机已安装，无需重复安装",
                );
                self.log.record(
                    format!(
                        "复用已安装的 {} (v{ver_label}, 来源={}): {}",
                        id.title(),
                        existing.source,
                        existing.executable.display()
                    ),
                    Some(api_key),
                );
                return PreloadedDesktop::AlreadySatisfied(existing);
            }
            DesktopInspection::NeedsUpgrade {
                app,
                minimum,
                reason,
            } => {
                {
                    let mut guard = self.state.lock().unwrap();
                    if let Some(row) = guard.rows.get_mut(&id) {
                        row.installed = false;
                        row.needs_upgrade = true;
                        row.installed_version = app.raw_version.clone();
                        row.upgrade_reason = Some(reason.clone());
                        row.version = Some(effective_meta.version.clone());
                    }
                }
                self.log.record(
                    format!(
                        "[版本升级] {} ({}) 不满足目标版本 v{minimum} ({reason})，开始准备升级至 v{}",
                        id.title(),
                        app.executable.display(),
                        effective_meta.version
                    ),
                    Some(api_key),
                );
                true
            }
            DesktopInspection::Missing => false,
        };

        let download_attempt = {
            let _dl_permit = self.download_semaphore.acquire().await.ok();
            self.update_row(id, StepStatus::Downloading, "准备下载...");
            let first = self
                .bundle
                .ensure_artifact_with_meta(id, &effective_meta, self.make_progress_cb(id))
                .await;

            // 瞬态网络流中断时先做一次 2s 退避确定性断点续传重试（复用 .part 进度，0 AI 消耗），
            // 再按需对 Orca 回退至内置稳定版本兜底。
            let after_retry = match first {
                Ok(src) => Ok(src),
                Err(err)
                    if crate::bundle::downloader::is_transient_network_download_error(&err) =>
                {
                    self.log.write_stage(
                        "WARN",
                        "download.retry",
                        format!(
                            "{} 下载流瞬态中断，2 秒后自动断点续传重试: {err}",
                            id.title()
                        ),
                        Some(api_key),
                    );
                    self.update_row(id, StepStatus::Downloading, "网络波动，正在断点续传重试...");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    self.bundle
                        .ensure_artifact_with_meta(id, &effective_meta, self.make_progress_cb(id))
                        .await
                }
                Err(err) => Err(err),
            };
            match after_retry {
                Ok(src) => Ok(src),
                Err(err)
                    if id == ComponentId::Orca
                        && effective_meta.sha256 != bundled_meta.sha256 =>
                {
                    self.log.record(
                        format!(
                            "[Orca 回退] 拉取最新远端版本 v{} 受阻 ({err})，自动回退至内置版本 v{}",
                            effective_meta.version, bundled_meta.version
                        ),
                        Some(api_key),
                    );
                    effective_meta = bundled_meta.clone();
                    effective_meta.minimum_version = effective_meta.version.clone();
                    self.bundle
                        .ensure_artifact_with_meta(id, &effective_meta, self.make_progress_cb(id))
                        .await
                }
                Err(err) => Err(err),
            }
        };

        match download_attempt {
            Ok(src) => {
                self.update_row_with_version(
                    id,
                    StepStatus::Pending,
                    Some(effective_meta.version.clone()),
                    if upgrading {
                        "已下载，等待更新..."
                    } else {
                        "已下载，等待安装..."
                    },
                );
                PreloadedDesktop::Downloaded {
                    src,
                    upgrading,
                    meta: effective_meta,
                }
            }
            Err(err) => {
                if crate::bundle::downloader::is_transient_network_download_error(&err) {
                    self.log.write_stage(
                        "WARN",
                        "download.retry",
                        format!(
                            "[跳过 AI 自愈] {} 下载失败原因为网络流中断或上游超时（已完成确定性断点续传重试），非本机环境问题，跳过无效 AI 排障",
                            id.title()
                        ),
                        Some(api_key),
                    );
                } else if !doctor_candidates.is_empty() {
                    let _doc_guard = self.auto_doctor_gate.lock().await;
                    let fault = self
                        .build_fault_context(
                            id,
                            "download",
                            format!("排查并修复阻碍下载 {} 安装包的本机缓存权限、锁占或代理环境异常", id.title()),
                            vec![format!("{} 安装包成功通过 SHA-256 校验并缓存至本地", id.title())],
                            err.clone(),
                            None,
                            Some(effective_meta.sha256.clone()),
                            bin_dir,
                            home,
                        )
                        .await;
                    let meta_for_retry = effective_meta.clone();
                    if let Ok(src) = doctor::repair_with_ai_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        doctor_candidates,
                        None,
                        &self.log,
                        || self.progress_briefs(),
                        |r, max| {
                            self.update_row(
                                id,
                                StepStatus::Healing,
                                format!("下载受阻，正在自动处理 ({r}/{max})..."),
                            );
                        },
                        |_| {
                            let m = meta_for_retry.clone();
                            async move {
                                self.bundle
                                    .ensure_artifact_with_meta(id, &m, self.make_progress_cb(id))
                                    .await
                            }
                        },
                    )
                    .await
                    {
                        self.update_row_with_version(
                            id,
                            StepStatus::Pending,
                            Some(effective_meta.version.clone()),
                            if upgrading {
                                "已下载，等待更新..."
                            } else {
                                "已下载，等待安装..."
                            },
                        );
                        return PreloadedDesktop::Downloaded {
                            src,
                            upgrading,
                            meta: effective_meta,
                        };
                    }
                }
                self.record_component_failure(
                    id,
                    "download",
                    &err,
                    primary_doc_model,
                    api_key,
                    "下载失败",
                );
                PreloadedDesktop::Failed
            }
        }
    }

    /// 当复用旧版 CLI 在关 4 探针命中上游明确的「版本过旧拒收」信号时，
    /// 直接确定性下载并安装受管官方新版 + 置尾刷新用户 PATH（0 AI 消耗），避免触发数分钟 AI 兜底。
    async fn try_deterministic_cli_upgrade_on_probe_failure(
        &self,
        id: ComponentId,
        current_bin: &std::path::Path,
        failed_results: &[&ModelProbeResult],
        home: &std::path::Path,
        api_key: &str,
    ) -> Option<cli::InstalledCli> {
        let mut matched = false;
        let mut required_ver: Option<semver::Version> = None;
        for res in failed_results {
            let Some(err_text) = res.error.as_deref() else {
                continue;
            };
            if let Some(req_opt) = verify::detect_cli_version_too_old_probe_error(id, err_text) {
                matched = true;
                if let Some(req_str) = req_opt {
                    if let Some(parsed) = desktop::parse_normalized_semver(&req_str) {
                        if required_ver
                            .as_ref()
                            .is_none_or(|cur| parsed.cmp_precedence(cur).is_gt())
                        {
                            required_ver = Some(parsed);
                        }
                    }
                }
            }
        }
        if !matched {
            return None;
        }
        let meta = self.bundle.manifest.components.get(&id)?;
        let bundled_semver = desktop::parse_normalized_semver(&meta.version)?;
        if let Some(req) = &required_ver {
            if bundled_semver.cmp_precedence(req).is_lt() {
                // 内置版本本身尚低于上游新要求，交由后续 AI/更新逻辑处理
                return None;
            }
        }
        let local_app = dirs::data_local_dir();
        let official_bin = cli::official_cli_binary_path(id, home, local_app.as_deref());
        let already_official = Self::same_binary_path(current_bin, &official_bin);
        let current_ver_str = verify::verify_cli_version(id, current_bin)
            .await
            .ok()
            .and_then(|out| cli::extract_semver_from_version_output(&out));
        let current_is_older = current_ver_str
            .as_deref()
            .and_then(desktop::parse_normalized_semver)
            .is_none_or(|cur| cur.cmp_precedence(&bundled_semver).is_lt());
        if already_official && !current_is_older {
            // 当前已经是受管官方同版本或更新版本，不重复重装
            return None;
        }

        self.log.write_stage(
            "INFO",
            "verify.auto_upgrade",
            format!(
                "[确定性自升级] {} ({} v{}) 命中旧版模型拒收信号，跳过 AI 兜底直接升级为官方标准版 v{}",
                id.title(),
                current_bin.display(),
                current_ver_str.as_deref().unwrap_or("unknown"),
                meta.version
            ),
            Some(api_key),
        );
        self.update_row(
            id,
            StepStatus::Installing,
            format!("检测到旧版不兼容新模型，正在自动升级至 v{}...", meta.version),
        );

        let src = self
            .bundle
            .ensure_artifact(id, self.make_progress_cb(id))
            .await
            .ok()?;
        let installed = cli::install_cli_official(
            id,
            &src,
            &meta.format,
            &meta.version,
            &self.bundle.manifest.target,
            home,
            local_app.as_deref(),
        )
        .ok()?;
        verify::verify_cli_version(id, &installed.binary_path)
            .await
            .ok()?;
        let official_dirs = preflight::official_cli_path_dirs(home, local_app.as_deref());
        let _ = env::ensure_user_paths(&official_dirs);
        Some(installed)
    }

    fn record_component_failure(
        &self,
        id: ComponentId,
        stage: &str,
        err: &str,
        doctor_model: Option<&str>,
        api_key: &str,
        row_detail: &str,
    ) {
        self.update_row(id, StepStatus::Failed, row_detail);
        self.set_component_telemetry(id, Some("failed"), None, None, None);
        self.log.record_task_summary(
            DoctorTaskRecord {
                component: id.as_str().to_owned(),
                stage: stage.to_owned(),
                deterministic_error: err.to_owned(),
                doctor_triggered: false,
                doctor_engine: None,
                engine_source: None,
                trigger_code: Some(if stage == "download" {
                    "download_failed".into()
                } else {
                    "install_failed".into()
                }),
                post_verify_passed: Some(false),
                doctor_model: doctor_model.map(str::to_owned),
                outcome: "failed".into(),
                rounds: 0,
                exit_code: None,
                elapsed_ms: 0,
                summary: err.to_owned(),
            },
            Some(api_key),
        );
        self.log
            .record(format!("[安装异常] {} ({stage}): {err}", id.title()), Some(api_key));
    }

    async fn install_preloaded_cli(
        &self,
        id: ComponentId,
        preloaded: PreloadedCli,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> Option<PathBuf> {
        let primary_doc_model = doctor_candidates.first().map(|c| c.model.as_str());
        match preloaded {
            PreloadedCli::Skipped | PreloadedCli::Failed => None,
            PreloadedCli::AlreadyInstalled(path) => Some(path),
            PreloadedCli::Downloaded(src) => {
                match self
                    .install_or_heal_cli_from_src(
                        id,
                        src,
                        bin_dir,
                        home,
                        api_key,
                        doctor_candidates,
                    )
                    .await
                {
                    Ok(path) => Some(path),
                    Err(err) => {
                        self.record_component_failure(
                            id,
                            "install_cli",
                            &err,
                            primary_doc_model,
                            api_key,
                            "安装失败",
                        );
                        None
                    }
                }
            }
        }
    }

    async fn install_preloaded_desktop(
        &self,
        id: ComponentId,
        preloaded: PreloadedDesktop,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> Option<PathBuf> {
        let primary_doc_model = doctor_candidates.first().map(|c| c.model.as_str());
        match preloaded {
            PreloadedDesktop::Skipped | PreloadedDesktop::Failed => None,
            PreloadedDesktop::AlreadySatisfied(app) => Some(app.executable),
            PreloadedDesktop::Downloaded {
                src,
                upgrading,
                meta,
            } => {
                match self
                    .install_or_heal_desktop_from_src(
                        id,
                        src,
                        upgrading,
                        &meta,
                        bin_dir,
                        home,
                        api_key,
                        doctor_candidates,
                    )
                    .await
                {
                    Ok(path) => Some(path),
                    Err(err) => {
                        self.record_component_failure(
                            id,
                            if upgrading {
                                "upgrade_desktop"
                            } else {
                                "install_desktop"
                            },
                            &err,
                            primary_doc_model,
                            api_key,
                            "安装失败",
                        );
                        None
                    }
                }
            }
        }
    }

    async fn install_or_heal_cli_from_src(
        &self,
        id: ComponentId,
        src: PathBuf,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> Result<PathBuf, String> {
        let meta = self
            .bundle
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("清单缺少 {}", id.as_str()))?;
        let started = Instant::now();
        let local_app = dirs::data_local_dir();
        self.update_row(id, StepStatus::Installing, "正在安装官方标准版...");

        let first_try = async {
            let installed = cli::install_cli_official(
                id,
                &src,
                &meta.format,
                &meta.version,
                &self.bundle.manifest.target,
                home,
                local_app.as_deref(),
            )?;
            verify::verify_cli_version(id, &installed.binary_path).await?;
            Ok::<cli::InstalledCli, String>(installed)
        }
        .await;

        match first_try {
            Ok(installed) => {
                self.record_path(id, installed.binary_path.clone());
                self.set_component_telemetry(
                    id,
                    None,
                    Some(installed.install_method),
                    Some(installed.binary_path.display().to_string()),
                    Some(started.elapsed().as_millis() as u64),
                );
                self.update_row(id, StepStatus::Installing, "安装完成，等待检查...");
                Ok(installed.binary_path)
            }
            Err(err) => {
                if doctor_candidates.is_empty() {
                    self.update_row(id, StepStatus::Failed, "安装失败");
                    return Err(format!(
                        "{} 确定性安装失败 ({err})，且当前账号未授权自愈模型",
                        id.title()
                    ));
                }
                let expected_bin = cli::official_cli_binary_path(id, home, local_app.as_deref());
                let mut criteria = vec![
                    format!("官方标准入口 {} 存在且具备可执行权限", expected_bin.display()),
                    format!("{} --version 可正常启动并返回退出码 0", expected_bin.display()),
                ];
                if id == ComponentId::Codex {
                    criteria.push("Codex 官方完整包包含 codex-package.json 及全部伴生运行库".into());
                }
                let fault = self
                    .build_fault_context(
                        id,
                        "install_cli",
                        format!(
                            "解除阻碍 {} 官方标准落盘或启动的环境问题，部署到 {} 并通过版本校验",
                            id.title(),
                            expected_bin.display()
                        ),
                        criteria,
                        err.clone(),
                        Some(src.clone()),
                        Some(meta.sha256.clone()),
                        bin_dir,
                        home,
                    )
                    .await;
                let src_c = src.clone();
                let fmt_c = meta.format.clone();
                let ver_c = meta.version.clone();
                let target_c = self.bundle.manifest.target.clone();
                let home_c = home.to_path_buf();
                let local_c = local_app.clone();
                let expected_bin_c = expected_bin.clone();
                let healed_bin = doctor::repair_with_ai_loop(
                    &self.bundle,
                    fault,
                    api_key,
                    doctor_candidates,
                    Some(id),
                    &self.log,
                    || self.progress_briefs(),
                    |r, max| {
                        self.update_row(
                            id,
                            StepStatus::Healing,
                            format!("正在自动处理异常 ({r}/{max})..."),
                        );
                    },
                    |_| {
                        let src_i = src_c.clone();
                        let fmt_i = fmt_c.clone();
                        let ver_i = ver_c.clone();
                        let target_i = target_c.clone();
                        let home_i = home_c.clone();
                        let local_i = local_c.clone();
                        let exp_i = expected_bin_c.clone();
                        async move {
                            let pkg_ok = id != ComponentId::Codex
                                || cli::verify_codex_binary_package_integrity(&exp_i).is_ok();
                            if exp_i.is_file()
                                && pkg_ok
                                && verify::verify_cli_version(id, &exp_i).await.is_ok()
                            {
                                return Ok(exp_i);
                            }
                            let installed = cli::install_cli_official(
                                id,
                                &src_i,
                                &fmt_i,
                                &ver_i,
                                &target_i,
                                &home_i,
                                local_i.as_deref(),
                            )?;
                            verify::verify_cli_version(id, &installed.binary_path).await?;
                            Ok(installed.binary_path)
                        }
                    },
                )
                .await
                .map_err(|heal_err| {
                    self.update_row(id, StepStatus::Failed, "安装失败");
                    format!("{} 确定性安装失败 ({err})，{heal_err}", id.title())
                })?;

                self.record_path(id, healed_bin.clone());
                self.set_component_telemetry(
                    id,
                    None,
                    None,
                    Some(healed_bin.display().to_string()),
                    Some(started.elapsed().as_millis() as u64),
                );
                self.update_row(id, StepStatus::Installing, "已自动修复，等待检查...");
                Ok(healed_bin)
            }
        }
    }

    async fn install_or_heal_desktop_from_src(
        &self,
        id: ComponentId,
        src: PathBuf,
        upgrading: bool,
        meta: &BundledArtifact,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_candidates: &[doctor::DoctorCandidate],
    ) -> Result<PathBuf, String> {
        // 桌面应用落盘前温和退出运行中的进程，防止覆写被锁：
        // - Orca：无论升级还是新装/半装残留进程，一律先温和退出（防止上次半安装或占坑 Orca.exe 锁死 NSIS `/S`）；
        // - CC Switch：仅升级且未开启代理接管时温和退出。
        let should_stop_before_install = match id {
            ComponentId::Orca => desktop::is_desktop_process_running(id),
            ComponentId::Ccswitch => {
                upgrading
                    && desktop::is_desktop_process_running(id)
                    && !ccswitch::inspect_proxy_managed_state(home).is_active_or_residual()
            }
            _ => false,
        };
        if should_stop_before_install {
            self.update_row(
                id,
                StepStatus::Installing,
                if upgrading {
                    "正在退出旧版以准备升级..."
                } else {
                    "正在退出运行中的进程以准备安装..."
                },
            );
            self.log.record(
                format!(
                    "检测到 {} 正在运行，温和退出后{}至 v{}",
                    id.title(),
                    if upgrading { "升级" } else { "安装" },
                    meta.version
                ),
                Some(api_key),
            );
            let _ = desktop::stop_desktop_process_gracefully(id).await;
        }
        self.update_row(
            id,
            StepStatus::Installing,
            if upgrading { "正在更新..." } else { "正在安装..." },
        );

        match desktop::install_desktop_artifact(
            id,
            &src,
            &meta.format,
            &meta.version,
            &meta.minimum_version,
        )
        .await
        {
            Ok(installed) => {
                let ver = installed.raw_version.unwrap_or_else(|| meta.version.clone());
                self.record_path(id, installed.executable.clone());
                self.update_row_with_version(
                    id,
                    StepStatus::Ready,
                    Some(ver),
                    if upgrading { "更新完成" } else { "安装完成" },
                );
                Ok(installed.executable)
            }
            Err(err) => {
                if doctor_candidates.is_empty() {
                    self.update_row(id, StepStatus::Failed, "安装失败");
                    return Err(format!(
                        "{} 静默安装失败 ({err})，且当前账号未授权自愈模型",
                        id.title()
                    ));
                }
                let stage = if upgrading {
                    "upgrade_desktop"
                } else {
                    "install_desktop"
                };
                let fault = self
                    .build_fault_context(
                        id,
                        stage,
                        format!(
                            "使用本地已校验安装包完成 {} v{} 的静默{}并确保应用入口可用",
                            id.title(),
                            meta.version,
                            if upgrading { "升级" } else { "安装" }
                        ),
                        vec![
                            format!("本机可检测到 {} 的有效主程序入口", id.title()),
                            format!("已安装版本不低于 v{}", meta.minimum_version),
                        ],
                        err.clone(),
                        Some(src.clone()),
                        Some(meta.sha256.clone()),
                        bin_dir,
                        home,
                    )
                    .await;
                let min_ver = meta.minimum_version.clone();
                let ver_fallback = meta.version.clone();
                let verified = doctor::repair_with_ai_loop(
                    &self.bundle,
                    fault,
                    api_key,
                    doctor_candidates,
                    None,
                    &self.log,
                    || self.progress_briefs(),
                    |r, max| {
                        self.update_row(
                            id,
                            StepStatus::Healing,
                            format!("正在自动处理异常 ({r}/{max})..."),
                        );
                    },
                    |_| {
                        let mv = min_ver.clone();
                        async move {
                            match desktop::inspect_installed_desktop(id, &mv) {
                                DesktopInspection::Satisfied(v) => Ok(v),
                                DesktopInspection::NeedsUpgrade { reason, .. } => {
                                    Err(format!("仍低于最低版本要求: {reason}"))
                                }
                                DesktopInspection::Missing => {
                                    Err("仍未检测到有效应用入口".into())
                                }
                            }
                        }
                    },
                )
                .await
                .map_err(|heal_err| {
                    self.update_row(id, StepStatus::Failed, "安装失败");
                    format!("{} 静默安装失败 ({err})，{heal_err}", id.title())
                })?;

                let ver = verified.raw_version.unwrap_or(ver_fallback);
                self.record_path(id, verified.executable.clone());
                self.update_row_with_version(
                    id,
                    StepStatus::Ready,
                    Some(ver),
                    "已自动修复并安装完成",
                );
                Ok(verified.executable)
            }
        }
    }
}

fn display_install_location(id: ComponentId, path: &std::path::Path) -> String {
    if !id.is_cli() {
        #[cfg(target_os = "macos")]
        if let Some(app_bundle) = path
            .ancestors()
            .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        {
            return app_bundle.display().to_string();
        }
    }
    path.parent()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn step_status_str(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Pending => "pending",
        StepStatus::Downloading => "downloading",
        StepStatus::Installing => "installing",
        StepStatus::Healing => "healing",
        StepStatus::Verifying => "verifying",
        StepStatus::Ready => "ready",
        StepStatus::Skipped => "skipped",
        StepStatus::Failed => "failed",
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunningCcswitchUpgradeAction {
    None,
    GracefulStopFirst,
    BlockedByActiveProxy,
}

fn plan_running_ccswitch_upgrade_action(
    ccswitch_running: bool,
    needs_upgrade: bool,
    proxy_active_or_residual: bool,
) -> RunningCcswitchUpgradeAction {
    if !ccswitch_running || !needs_upgrade {
        return RunningCcswitchUpgradeAction::None;
    }
    if proxy_active_or_residual {
        RunningCcswitchUpgradeAction::BlockedByActiveProxy
    } else {
        RunningCcswitchUpgradeAction::GracefulStopFirst
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coordinator_applies_model_plan_and_marks_unauthorized_agents_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": crate::bundle::host_target(),
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "msi", "relativePath": "payload/ccswitch/stub", "sha256": "00" },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "nsis", "relativePath": "payload/orca/stub", "sha256": "00" },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.3", "minimumVersion": "0.177.0", "format": "binary", "relativePath": "payload/codex/stub", "sha256": "00" },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "00" },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.23", "minimumVersion": "1.5.23", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "00" }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::new(bundle);

        let catalog = json!({
            "data": [
                { "id": "gpt-5.3-codex", "family": "gpt", "tools": ["Codex"] },
                { "id": "claude-sonnet-4-6", "family": "claude", "tools": ["Claude Code"] }
            ]
        });
        let mut plan = models::plan_models_from_catalog(&catalog).unwrap();
        plan.key_fingerprint = "fp-1".into();
        coord.apply_model_plan(plan);

        let guard = coord.state.lock().unwrap();
        assert_eq!(guard.rows[&ComponentId::Codex].status, StepStatus::Pending);
        assert_eq!(
            guard.rows[&ComponentId::Codex].selected_model.as_deref(),
            Some("gpt-5.3-codex")
        );
        assert_eq!(guard.rows[&ComponentId::Claude].status, StepStatus::Pending);
        assert_eq!(
            guard.rows[&ComponentId::Claude].selected_model.as_deref(),
            Some("claude-sonnet-4-6")
        );
        // Agy 与 Grok 未被当前 Key 授权，必须自动标记为 Skipped
        assert_eq!(guard.rows[&ComponentId::Agy].status, StepStatus::Skipped);
        assert_eq!(guard.rows[&ComponentId::Agy].selected_model, None);
        assert_eq!(guard.rows[&ComponentId::Grok].status, StepStatus::Skipped);
        assert_eq!(guard.rows[&ComponentId::Grok].selected_model, None);
        drop(guard);

        // Orca 始终必装，不可跳过
        let snap = coord.snapshot();
        assert!(snap.install_orca);
        // 界面与流水线展示顺序：4 个 CLI -> CC Switch -> Orca（最后安装）
        let row_order: Vec<ComponentId> = snap.rows.iter().map(|r| r.id).collect();
        assert_eq!(
            row_order,
            vec![
                ComponentId::Codex,
                ComponentId::Claude,
                ComponentId::Agy,
                ComponentId::Grok,
                ComponentId::Ccswitch,
                ComponentId::Orca,
            ]
        );
        let orca_row = snap.rows.iter().find(|r| r.id == ComponentId::Orca).unwrap();
        assert_ne!(orca_row.status, StepStatus::Skipped);
    }

    #[test]
    fn builds_auto_install_report_for_both_success_and_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": crate::bundle::host_target(),
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "msi", "relativePath": "payload/ccswitch/stub", "sha256": "00" },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "nsis", "relativePath": "payload/orca/stub", "sha256": "00" },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.3", "minimumVersion": "0.177.0", "format": "binary", "relativePath": "payload/codex/stub", "sha256": "00" },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "00" },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.23", "minimumVersion": "1.5.23", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "00" }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::new(bundle);

        // 1. 全部成功 -> stage=Ready, categories=[], 带自动成功标记
        for id in ComponentId::ALL {
            coord.update_row(id, StepStatus::Ready, "已完成");
        }
        let ok_snap = coord.snapshot();
        let (ok_req, ok_stage, _) = coord.build_auto_install_report(&ok_snap, None);
        assert_eq!(ok_stage, FeedbackStage::Ready);
        assert!(ok_req.categories.is_empty());
        assert!(ok_req.platform.is_none());
        assert!(ok_req.description.starts_with("[自动上报:安装成功]"));
        let ok_payload = feedback::build_feedback_payload(
            &ok_req,
            ok_stage,
            Some(12),
            "sk-test-secret",
            &coord.log,
        )
        .unwrap();
        assert_eq!(ok_payload["stage"], "ready");

        // 2. 存在组件探针失败 -> stage=Failed, platform=codex, categories 含 客户端连接
        coord.update_row(ComponentId::Codex, StepStatus::Failed, "连接检查未通过");
        coord.log.record_task_summary(
            DoctorTaskRecord {
                component: "codex".into(),
                stage: "verify_probe".into(),
                deterministic_error: "Codex 401 Unauthorized".into(),
                doctor_triggered: false,
                doctor_engine: None,
                engine_source: None,
                trigger_code: Some("gate4_model_probe".into()),
                post_verify_passed: Some(false),
                doctor_model: Some("gpt-5.2-codex".into()),
                outcome: "probe_failed".into(),
                rounds: 0,
                exit_code: Some(1),
                elapsed_ms: 4200,
                summary: "401".into(),
            },
            Some("sk-test-secret"),
        );
        let fail_snap = coord.snapshot();
        let (fail_req, fail_stage, _) = coord.build_auto_install_report(&fail_snap, None);
        assert_eq!(fail_stage, FeedbackStage::Failed);
        assert_eq!(fail_req.platform.as_deref(), Some("codex"));
        assert!(fail_req.categories.iter().any(|c| c == "客户端连接"));
        assert!(fail_req.categories.iter().any(|c| c == "密钥与权限"));
        assert!(fail_req.description.starts_with("[自动上报:安装失败]"));
        let fail_payload = feedback::build_feedback_payload(
            &fail_req,
            fail_stage,
            Some(25),
            "sk-test-secret",
            &coord.log,
        )
        .unwrap();
        assert_eq!(fail_payload["stage"], "failed");
        assert_eq!(fail_payload["platform"], "codex");
    }

    #[test]
    fn builds_v2_quantitative_report_with_four_gates_and_legacy_migration() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": crate::bundle::host_target(),
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "msi", "relativePath": "payload/ccswitch/stub", "sha256": "00" },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "nsis", "relativePath": "payload/orca/stub", "sha256": "00" },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "00" },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "00" },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "00" }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::new(bundle);
        coord.state.lock().unwrap().legacy_migration = Some(LegacyMigrationReport {
            detected: true,
            cleaned_paths: vec![r"%LOCALAPPDATA%\TokenMatrix\bin\codex.exe".into()],
            outcome: "migrated".into(),
        });
        coord.set_component_telemetry(
            ComponentId::Codex,
            Some("migrated"),
            Some("official_standalone"),
            Some("~/.local/bin/codex".into()),
            Some(8400),
        );
        coord.record_component_gate(
            ComponentId::Codex,
            InstallGateReport {
                gate: "entry".into(),
                ok: true,
                healed_by_ai: None,
                code: None,
                message: Some("第一顺位命中一致".into()),
            },
        );
        coord.record_component_gate(
            ComponentId::Codex,
            InstallGateReport {
                gate: "integrity".into(),
                ok: true,
                healed_by_ai: None,
                code: None,
                message: Some("官方完整包就绪".into()),
            },
        );
        coord.update_row(ComponentId::Codex, StepStatus::Ready, "已就绪");

        let snap = coord.snapshot();
        let report = coord.build_quantitative_report("sk-test-secret", &snap, None, false, None, None, None);
        assert_eq!(report.device.schema_version, 2);
        assert_eq!(report.trigger_mode, "auto_install");
        assert!(report.legacy_migration.as_ref().is_some_and(|m| m.detected && m.outcome == "migrated"));
        let codex = report.components.iter().find(|c| c.id == "codex").unwrap();
        assert_eq!(codex.install_action.as_deref(), Some("migrated"));
        assert_eq!(codex.install_method.as_deref(), Some("official_standalone"));
        assert_eq!(codex.gates.len(), 2);
    }

    #[tokio::test]
    async fn interactive_repair_session_controls_mutex_note_reorient_reply_and_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": crate::bundle::host_target(),
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "msi", "relativePath": "payload/ccswitch/stub", "sha256": "00" },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "nsis", "relativePath": "payload/orca/stub", "sha256": "00" },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "00" },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "00" },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "00" }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = Arc::new(SetupCoordinator::new(bundle));

        // 1. 占用互斥锁 gate 时，重复启动安装或修复均被立即拒绝
        let held_gate = Arc::clone(&coord.gate).try_lock_owned().unwrap();
        let dup_repair = coord.start_ai_repair_session(AiRepairRequest {
            component: "claude".into(),
            issue_ids: Vec::new(),
            custom_description: String::new(),
            images: Vec::new(),
        });
        assert!(dup_repair.is_err());
        let dup_install = coord.run_full_install().await;
        assert!(dup_install.is_err());
        drop(held_gate);

        // 2. 注入模拟活跃会话，验证 note -> reorient -> reply -> cancel 全链路状态机与通道信号
        let attach_dir = tmp.path().join("attach");
        let (control_tx, control_rx) =
            tokio::sync::watch::channel(doctor::RepairControlState::default());
        {
            let mut sg = coord.repair_session.lock().unwrap();
            *sg = Some(ActiveRepairSession {
                control_tx,
                reply_tx: None,
                pending_notes: Vec::new(),
                attachments_dir: attach_dir.clone(),
                attachment_seq: 1,
            });
            let mut st = coord.state.lock().unwrap();
            st.ai_repair.running = true;
            st.ai_repair.phase = AiRepairPhase::Running;
            st.ai_repair.started_at = now_ms();
        }

        // note_ai_repair 记录线索 + 附件并点亮 has_pending_note
        let snap1 = coord
            .note_ai_repair(RepairNoteRequest {
                text: "代理端口是 7897".into(),
                images: vec![repair::RepairImageAttachment {
                    name: "clue.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                }],
                reorient: false,
            })
            .unwrap();
        assert!(snap1.ai_repair.has_pending_note);
        assert_eq!(snap1.ai_repair.steps.len(), 1);
        assert_eq!(snap1.ai_repair.steps[0].kind, RepairStepKind::User);
        assert!(attach_dir.join("note-1-1.png").is_file());

        // reorient_ai_repair 递增 reorient_gen 并清除 has_pending_note
        let snap2 = coord.reorient_ai_repair().unwrap();
        assert!(!snap2.ai_repair.has_pending_note);
        assert_eq!(control_rx.borrow().reorient_gen, 1);

        // 挂载 reply_tx 模拟 WaitingUser，验证 reply_ai_repair 唤醒并回到 Running
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        {
            coord.repair_session.lock().unwrap().as_mut().unwrap().reply_tx = Some(reply_tx);
            coord.state.lock().unwrap().ai_repair.phase = AiRepairPhase::WaitingUser;
        }
        let snap3 = coord
            .reply_ai_repair(RepairReplyRequest {
                option_id: Some("prefer_new".into()),
                option_label: Some("优先使用新版".into()),
                text: String::new(),
                images: Vec::new(),
            })
            .unwrap();
        assert_eq!(snap3.ai_repair.phase, AiRepairPhase::Running);
        let received = reply_rx.await.unwrap();
        assert_eq!(received.reply_text, "优先使用新版");

        // cancel_ai_repair 置位 cancel 并释放悬挂中的 reply_tx
        let (reply_tx2, reply_rx2) = tokio::sync::oneshot::channel();
        coord.repair_session.lock().unwrap().as_mut().unwrap().reply_tx = Some(reply_tx2);
        let _ = coord.cancel_ai_repair().unwrap();
        assert!(control_rx.borrow().cancel);
        assert!(reply_rx2.await.is_err());
    }

    #[test]
    fn effective_version_bounds_prefers_gateway_constraints_and_allows_unbounded_cli_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "dmg", "relativePath": "payload/ccswitch/stub", "sha256": "0".repeat(64) },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "dmg", "relativePath": "payload/orca/stub", "sha256": "0".repeat(64) },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "0".repeat(64) },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "0".repeat(64) },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "0".repeat(64) }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        // 默认无网关限制时：Codex/Agy 不被写死的最新版卡死，Claude 保底满足新模型与探针底线 2.1.290，桌面端仍保留兼容下限
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Codex),
            (Some("0.1.0".into()), None)
        );
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Claude),
            (Some("2.1.290".into()), None)
        );
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Ccswitch),
            (Some("4.0.50".into()), None)
        );
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Orca),
            (Some("1.4.298".into()), None)
        );

        // 远端下发低于 Claude 探针底线的 minVersion 时仍自动抬升至 2.1.290
        {
            let mut st = coord.state.lock().unwrap();
            st.site_config = Some(InstallerSiteConfig {
                client_constraints: crate::site_config::ClientConstraintsConfig {
                    claude: Some(crate::site_config::ClientVersionConstraint {
                        min_version: Some("1.0.103".into()),
                        max_version: None,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Claude),
            (Some("2.1.290".into()), None)
        );


        // 网关下发 clientConstraints 后，按服务端区间生效
        {
            let mut st = coord.state.lock().unwrap();
            st.site_config = Some(InstallerSiteConfig {
                client_constraints: crate::site_config::ClientConstraintsConfig {
                    codex: Some(crate::site_config::ClientVersionConstraint {
                        min_version: Some("0.142.0".into()),
                        max_version: Some("0.200.0".into()),
                    }),
                    claude: Some(crate::site_config::ClientVersionConstraint {
                        min_version: Some("2.1.300".into()),
                        max_version: None,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Codex),
            (Some("0.142.0".into()), Some("0.200.0".into()))
        );
        assert_eq!(
            coord.effective_version_bounds(ComponentId::Claude),
            (Some("2.1.300".into()), None)
        );
    }

    #[test]
    fn snapshot_exposes_account_nickname_and_upgrade_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "dmg", "relativePath": "payload/ccswitch/stub", "sha256": "0".repeat(64) },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "dmg", "relativePath": "payload/orca/stub", "sha256": "0".repeat(64) },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "0".repeat(64) },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "0".repeat(64) },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "0".repeat(64) }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        credential::save_api_key("sk-test-1234567890").unwrap();
        credential::save_account_email("jason@example.com");
        credential::save_account_nickname("Jason");
        {
            let mut st = coord.state.lock().unwrap();
            let cc = st.rows.get_mut(&ComponentId::Ccswitch).unwrap();
            cc.installed = false;
            cc.installed_version = Some("3.20.0".into());
            cc.needs_upgrade = true;
            cc.upgrade_reason = Some("已装版本 v3.20.0 低于最低要求 v4.0.50".into());
        }

        let snap = coord.snapshot();
        assert_eq!(snap.account_email.as_deref(), Some("jason@example.com"));
        assert_eq!(snap.account_nickname.as_deref(), Some("Jason"));
        let cc = snap
            .rows
            .iter()
            .find(|r| r.id == ComponentId::Ccswitch)
            .unwrap();
        assert!(!cc.installed);
        assert!(cc.needs_upgrade);
        assert_eq!(cc.installed_version.as_deref(), Some("3.20.0"));

        let _ = credential::delete_api_key();
    }

    #[test]
    fn lightweight_probe_specs_picks_cheapest_tier_when_unsubsidized() {
        let specs = vec![
            ProbeModelSpec { id: "claude-fable-5-2".into(), tier: "旗舰".into() },
            ProbeModelSpec { id: "claude-sonnet-5-5".into(), tier: "日常".into() },
            ProbeModelSpec { id: "claude-haiku-5-5".into(), tier: "轻量".into() },
        ];
        let picked = SetupCoordinator::lightweight_probe_specs(&specs);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, "claude-haiku-5-5");

        let codex_specs = vec![
            ProbeModelSpec { id: "gpt-6.3-astra".into(), tier: "旗舰".into() },
            ProbeModelSpec { id: "gpt-6.2-sol".into(), tier: "日常".into() },
        ];
        let codex_picked = SetupCoordinator::lightweight_probe_specs(&codex_specs);
        assert_eq!(codex_picked.len(), 1);
        assert_eq!(codex_picked[0].id, "gpt-6.2-sol");
    }

    #[test]
    fn infer_readiness_error_component_attributes_claude_errors_accurately() {
        let installed = [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy];
        assert_eq!(
            SetupCoordinator::infer_readiness_error_component(
                "Claude Code 标准程序缺失: C:\\Users\\test\\.local\\bin\\claude.exe",
                &installed,
            ),
            ComponentId::Claude
        );
        assert_eq!(
            SetupCoordinator::infer_readiness_error_component(
                "Antigravity CLI 配置文件缺失",
                &installed,
            ),
            ComponentId::Agy
        );
    }

    #[test]
    fn running_old_ccswitch_without_proxy_uses_deterministic_graceful_stop_first() {
        assert_eq!(
            plan_running_ccswitch_upgrade_action(true, true, false),
            RunningCcswitchUpgradeAction::GracefulStopFirst
        );
        assert_eq!(
            plan_running_ccswitch_upgrade_action(true, true, true),
            RunningCcswitchUpgradeAction::BlockedByActiveProxy
        );
        assert_eq!(
            plan_running_ccswitch_upgrade_action(false, true, false),
            RunningCcswitchUpgradeAction::None
        );
        assert_eq!(
            plan_running_ccswitch_upgrade_action(true, false, false),
            RunningCcswitchUpgradeAction::None
        );
        assert_eq!(
            plan_running_ccswitch_upgrade_action(false, true, true),
            RunningCcswitchUpgradeAction::None
        );
    }

    #[test]
    fn preflight_proxy_allows_running_non_proxy_ccswitch_and_blocks_proxy_managed() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-placeholder-normal"}}"#,
        )
        .unwrap();

        let state = ccswitch::ensure_ccswitch_safe_for_sync(tmp.path(), true).unwrap();
        assert!(!state.is_active_or_residual());
        assert_eq!(
            plan_running_ccswitch_upgrade_action(true, true, state.is_active_or_residual()),
            RunningCcswitchUpgradeAction::GracefulStopFirst
        );

        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"PROXY_MANAGED"}}"#,
        )
        .unwrap();
        let err = ccswitch::ensure_ccswitch_safe_for_sync(tmp.path(), true).unwrap_err();
        assert!(err.contains("PROXY_MANAGED"));
        let residual = ccswitch::inspect_proxy_managed_state(tmp.path());
        assert_eq!(
            plan_running_ccswitch_upgrade_action(true, true, residual.is_active_or_residual()),
            RunningCcswitchUpgradeAction::BlockedByActiveProxy
        );
    }

    #[test]
    fn clear_quota_failed_rows_resets_only_quota_failures_and_clears_needs_recharge() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "dmg", "relativePath": "payload/ccswitch/stub", "sha256": "0".repeat(64) },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "dmg", "relativePath": "payload/orca/stub", "sha256": "0".repeat(64) },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "0".repeat(64) },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "0".repeat(64) },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "0".repeat(64) }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        coord.set_needs_recharge(true);
        {
            let mut st = coord.state.lock().unwrap();
            let codex = st.rows.get_mut(&ComponentId::Codex).unwrap();
            codex.status = StepStatus::Failed;
            codex.detail = "当前模型钱包余额不足，充值后自动继续验证".into();

            let claude = st.rows.get_mut(&ComponentId::Claude).unwrap();
            claude.status = StepStatus::Failed;
            claude.detail = "模型验收未通过: claude-sonnet-5-5".into();
            claude.model_probes = vec![ModelProbeResult {
                model: "claude-sonnet-5-5".into(),
                tier: "日常".into(),
                ok: false,
                elapsed_ms: 310,
                error: Some(models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.into()),
            }];

            let agy = st.rows.get_mut(&ComponentId::Agy).unwrap();
            agy.status = StepStatus::Failed;
            agy.detail = "本地配置文件缺失".into();
        }

        assert!(coord.snapshot().needs_recharge);

        coord.set_needs_recharge(false);
        coord.clear_quota_failed_rows();

        let snap = coord.snapshot();
        assert!(!snap.needs_recharge);
        assert_eq!(snap.recharge_action_path, None);
        let row_of = |id: ComponentId| snap.rows.iter().find(|r| r.id == id).unwrap().clone();
        assert_eq!(row_of(ComponentId::Codex).status, StepStatus::Pending);
        assert!(row_of(ComponentId::Codex).detail.is_empty());
        assert_eq!(row_of(ComponentId::Claude).status, StepStatus::Pending);
        assert!(row_of(ComponentId::Claude).model_probes.is_empty());
        assert_eq!(row_of(ComponentId::Agy).status, StepStatus::Failed);
        assert_eq!(row_of(ComponentId::Agy).detail, "本地配置文件缺失");
    }

    #[tokio::test]
    async fn resolve_and_sync_cli_metadata_after_repair_switches_off_legacy_path_and_refreshes_gates() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "dmg", "relativePath": "payload/ccswitch/stub", "sha256": "0".repeat(64) },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "dmg", "relativePath": "payload/orca/stub", "sha256": "0".repeat(64) },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "0".repeat(64) },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "0".repeat(64) },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "0".repeat(64) }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        let fake_home = tmp.path().join("home");
        let managed_bin_dir = fake_home.join(".local").join("bin");
        let legacy_dir = tmp.path().join("legacy");
        std::fs::create_dir_all(&managed_bin_dir).unwrap();
        std::fs::create_dir_all(&legacy_dir).unwrap();

        let legacy_bin = legacy_dir.join(cli::binary_filename(ComponentId::Claude));
        let new_managed_bin = managed_bin_dir.join(cli::binary_filename(ComponentId::Claude));

        // 模拟修复前：旧版 v1.0.103 留在外部目录，报告记录了旧版本与失败的 probe gate
        coord.record_path(ComponentId::Claude, legacy_bin.clone());
        coord.update_row_with_version(
            ComponentId::Claude,
            StepStatus::Failed,
            Some("1.0.103".into()),
            "模型验收未通过",
        );
        coord.set_component_telemetry(
            ComponentId::Claude,
            Some("reused"),
            Some("external_brew"),
            Some(legacy_bin.display().to_string()),
            Some(0),
        );
        coord.record_component_gate(
            ComponentId::Claude,
            InstallGateReport {
                gate: "probe".into(),
                ok: false,
                healed_by_ai: None,
                code: Some("gate4_model_probe".into()),
                message: Some("0/4 主模型通过".into()),
            },
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&legacy_bin, "#!/bin/sh\necho \"1.0.103 (Claude Code)\"\n").unwrap();
            std::fs::set_permissions(&legacy_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(&new_managed_bin, "#!/bin/sh\necho \"2.1.334 (Claude Code)\"\n")
                .unwrap();
            std::fs::set_permissions(&new_managed_bin, std::fs::Permissions::from_mode(0o755))
                .unwrap();

            // 动态重解析必须跳过外部旧版 legacy_bin，切换到受管目录的新版 v2.1.334
            let resolved = coord
                .resolve_active_cli_after_repair(
                    ComponentId::Claude,
                    &managed_bin_dir,
                    &fake_home,
                    Some(legacy_bin.as_path()),
                )
                .await
                .expect("should resolve new managed claude binary");
            assert_eq!(resolved.binary_path, new_managed_bin);
            assert_eq!(resolved.version.as_deref(), Some("2.1.334"));
            assert_eq!(resolved.install_method, "official_native");

            coord
                .sync_cli_metadata_after_repair(
                    ComponentId::Claude,
                    &resolved,
                    &fake_home,
                    4,
                    4,
                    true,
                    true,
                )
                .await;
        }

        #[cfg(not(unix))]
        {
            std::fs::write(&legacy_bin, b"old").unwrap();
            std::fs::write(&new_managed_bin, b"new").unwrap();
            let resolved = ResolvedCliBinary {
                binary_path: new_managed_bin.clone(),
                version: Some("2.1.334".into()),
                install_method: "official_native",
            };
            coord
                .sync_cli_metadata_after_repair(
                    ComponentId::Claude,
                    &resolved,
                    &fake_home,
                    4,
                    4,
                    true,
                    true,
                )
                .await;
        }

        let snap = coord.snapshot();
        let report = coord.build_quantitative_report(
            "sk-mock-report-test-key",
            &snap,
            None,
            true,
            Some(1200),
            Some("success"),
            None,
        );
        let claude = report
            .components
            .iter()
            .find(|c| c.id == "claude")
            .expect("claude component in report");
        assert_eq!(claude.status, "ready");
        assert_eq!(claude.version.as_deref(), Some("2.1.334"));
        assert_eq!(claude.install_method.as_deref(), Some("official_native"));
        let probe_gate = claude
            .gates
            .iter()
            .find(|g| g.gate == "probe")
            .expect("probe gate");
        assert!(probe_gate.ok);
        assert_eq!(probe_gate.healed_by_ai, Some(true));
        assert_eq!(probe_gate.message.as_deref(), Some("4/4 主模型通过"));
    }

    #[test]
    fn disconnect_key_proactively_removes_orca_wallet_handoff_file() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.51", "minimumVersion": "4.0.50", "format": "dmg", "relativePath": "payload/ccswitch/stub", "sha256": "0".repeat(64) },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.299", "minimumVersion": "1.4.298", "format": "dmg", "relativePath": "payload/orca/stub", "sha256": "0".repeat(64) },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.177.4", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "0".repeat(64) },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "0".repeat(64) },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "0".repeat(64) }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        let fake_home = tmp.path().join("home");
        std::fs::create_dir_all(&fake_home).unwrap();
        let fp = credential::key_fingerprint("sk-disconnect-test-key-123456");
        let tok = crate::site_config::InstallerPluginToken {
            access_token: "tmo_disconnect_cleanup_token_1234567890".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        let handoff_path = orca_plugin::write_plugin_handoff_file(
            &fake_home,
            &tok,
            "https://www.token-matrix.com",
            &fp,
        )
        .unwrap();
        assert!(handoff_path.is_file());

        let snap = coord.disconnect_key_in_home(Some(&fake_home)).unwrap();
        assert!(!snap.connected);
        assert!(
            !handoff_path.exists(),
            "disconnect_key must proactively remove ~/.token-matrix/orca-wallet-handoff.json"
        );
    }

    #[tokio::test]
    async fn deferred_close_drain_only_engages_while_activating_and_wakes_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {}
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = Arc::new(SetupCoordinator::with_diagnostics_and_state_dir(
            bundle,
            Diagnostics::in_memory(),
            Some(tmp.path().join("state")),
        ));

        // 未处于激活收尾态时直接允许立即退出
        assert!(!coord.should_defer_exit_for_orca_plugin());

        // 进入激活收尾态后仅首次拦截关窗，并在完成通知到来时立即唤醒（绝不死等 5s 超时）
        coord
            .orca_plugin_activating_now
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(coord.should_defer_exit_for_orca_plugin());
        assert!(!coord.should_defer_exit_for_orca_plugin());

        let coord_wake = Arc::clone(&coord);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            coord_wake
                .orca_plugin_activating_now
                .store(false, std::sync::atomic::Ordering::SeqCst);
            coord_wake.orca_plugin_finish_notify.notify_waiters();
        });

        let started = Instant::now();
        coord
            .wait_orca_plugin_drain_or_timeout(std::time::Duration::from_secs(5))
            .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "expected immediate wake on finish notify, elapsed={:?}",
            started.elapsed()
        );
    }

    #[test]
    fn coordinator_restores_pending_wallet_plugin_ui_status_from_persisted_state() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": false,
            "components": {}
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let st = SetupStateFile {
            managed_lifecycle: ManagedLifecycle::Active,
            pending_orca_wallet_plugin: true,
            last_wallet_plugin_version: Some("1.2.1".into()),
            last_install_report_key: Some("11111111-2222-4333-8444-555555555555".into()),
            ..SetupStateFile::default()
        };
        state::save_state(&state_dir, &st).unwrap();

        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics_and_state_dir(
            bundle,
            Diagnostics::in_memory(),
            Some(state_dir),
        );
        assert_eq!(
            coord.state.lock().unwrap().orca_wallet_plugin_status,
            OrcaWalletPluginUiStatus::Pending
        );
    }

    #[tokio::test]
    async fn check_site_install_balance_allows_zero_balance_subscription_and_guards_action_path() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "target": "macos-arm64",
            "mode": "thin",
            "stub": true,
            "components": {}
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());

        let server = tokio::spawn(async move {
            let bodies = [
                // 1. 纯订阅 ¥0 余额：eligible=true -> 必须放行
                r#"{"balanceFen":0,"balanceE4":0,"minInstallFen":1000,"minInstallE4":100000,"eligible":true,"eligibilitySource":"subscription","hasActiveSubscription":true,"subscriptionPlanName":"Pro 订阅","actionPath":"/console/subscription","notice":null,"stale":false}"#,
                // 2. 不满足门槛 + 合法相对路径 /console/subscription?from=installer + 自定义 notice
                r#"{"balanceFen":0,"balanceE4":0,"minInstallFen":1000,"minInstallE4":100000,"eligible":false,"eligibilitySource":"none","hasActiveSubscription":false,"actionPath":"/console/subscription?from=installer","notice":"请前往官网开通订阅或充值后继续","stale":false}"#,
                // 3. 恶意 actionPath 必须拒收并回退 WALLET_RECHARGE_PATH
                r#"{"balanceFen":200,"balanceE4":20000,"minInstallFen":1000,"minInstallE4":100000,"eligible":false,"actionPath":"https://evil.example/console/subscription","notice":null,"stale":false}"#,
            ];
            for body in bodies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        // 1. 纯订阅 ¥0 余额必须放行，needs_recharge 保持 false
        coord
            .check_site_install_balance_with_root(&site_root, "sk-tm-sub-zero-test-key")
            .await
            .expect("pure subscription ¥0 balance must pass balance gate");
        assert!(!coord.snapshot().needs_recharge);

        // 2. eligible=false 时透传服务端 notice 与合法相对路径
        let err1 = coord
            .check_site_install_balance_with_root(&site_root, "sk-tm-sub-zero-test-key")
            .await
            .unwrap_err();
        assert_eq!(err1, "请前往官网开通订阅或充值后继续");
        let snap1 = coord.snapshot();
        assert!(snap1.needs_recharge);
        assert_eq!(
            snap1.recharge_notice.as_deref(),
            Some("请前往官网开通订阅或充值后继续")
        );
        assert_eq!(
            snap1.recharge_action_path.as_deref(),
            Some(auth::SUBSCRIPTION_INSTALLER_PATH)
        );

        // 3. 恶意 actionPath 被拒收并安全回退钱包充值路径，缺省 notice 回退 ¥10 文案
        let err2 = coord
            .check_site_install_balance_with_root(&site_root, "sk-tm-sub-zero-test-key")
            .await
            .unwrap_err();
        assert!(err2.contains("¥2.00") && err2.contains("¥10"), "got: {err2}");
        let snap2 = coord.snapshot();
        assert!(snap2.needs_recharge);
        assert_eq!(
            snap2.recharge_action_path.as_deref(),
            Some(auth::WALLET_RECHARGE_PATH)
        );

        server.await.unwrap();
    }

    #[test]
    fn existing_user_upgrade_preserves_ready_clis_and_marks_newly_authorized_grok_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = json!({
            "schemaVersion": 2,
            "target": crate::bundle::host_target(),
            "mode": "thin",
            "stub": true,
            "components": {
                "ccswitch": { "id": "ccswitch", "title": "CC Switch", "kind": "desktop", "version": "4.0.65", "minimumVersion": "4.0.65", "format": "dmg", "relativePath": "payload/ccswitch/stub", "sha256": "0".repeat(64) },
                "orca": { "id": "orca", "title": "Orca", "kind": "desktop", "version": "1.4.327", "minimumVersion": "1.4.327", "format": "dmg", "relativePath": "payload/orca/stub", "sha256": "0".repeat(64) },
                "codex": { "id": "codex", "title": "Codex CLI", "kind": "cli", "version": "0.178.0", "minimumVersion": "0.177.0", "format": "codex_package", "relativePath": "payload/codex/stub", "sha256": "0".repeat(64) },
                "claude": { "id": "claude", "title": "Claude Code", "kind": "cli", "version": "2.1.334", "minimumVersion": "2.1.334", "format": "binary", "relativePath": "payload/claude/stub", "sha256": "0".repeat(64) },
                "agy": { "id": "agy", "title": "Antigravity CLI", "kind": "cli", "version": "1.5.30", "minimumVersion": "1.5.30", "format": "binary", "relativePath": "payload/agy/stub", "sha256": "0".repeat(64) },
                "grok": { "id": "grok", "title": "Grok Build", "kind": "cli", "version": "1.0.122", "minimumVersion": "1.0.122", "format": "binary", "relativePath": "payload/grok/stub", "sha256": "0".repeat(64) }
            }
        });
        std::fs::write(
            tmp.path().join("bundle-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let bundle = OfflineBundle::load(tmp.path().to_path_buf()).unwrap();
        let coord = SetupCoordinator::with_diagnostics(bundle, Diagnostics::in_memory());

        // 模拟老用户已装齐 Codex/Claude/Agy，CC Switch/Orca 旧版需升级，且 Grok Build 尚未安装
        {
            let mut guard = coord.state.lock().unwrap();
            for cid in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
                let fake_bin = tmp.path().join(cli::binary_filename(cid));
                std::fs::write(&fake_bin, b"existing-cli").unwrap();
                guard.installed_paths.insert(cid, fake_bin);
                let row = guard.rows.get_mut(&cid).unwrap();
                row.installed = true;
                row.needs_upgrade = false;
                row.status = StepStatus::Ready;
            }
            for cid in [ComponentId::Ccswitch, ComponentId::Orca] {
                let row = guard.rows.get_mut(&cid).unwrap();
                row.installed = true;
                row.needs_upgrade = true;
                row.status = StepStatus::Pending;
            }
            let grok_row = guard.rows.get_mut(&ComponentId::Grok).unwrap();
            grok_row.installed = false;
            grok_row.needs_upgrade = false;
            grok_row.status = StepStatus::Pending;
        }

        // 1. 账号已开放 Grok 权限：老 CLI 保持就绪复用，CC Switch/Orca 保持需升级，Grok Build 标为待安装且选中 grok-4.7
        let full_catalog = json!({
            "data": [
                { "id": "gpt-6.3-astra", "family": "gpt", "tools": ["Codex CLI"] },
                { "id": "claude-sonnet-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gemini-4-carbon", "family": "gemini", "tools": ["Antigravity CLI"] },
                { "id": "grok-4.7", "family": "grok", "tools": ["Grok Build"] }
            ]
        });
        let full_plan = models::plan_models_from_catalog(&full_catalog).unwrap();
        coord.apply_model_plan_with_secret(full_plan, Some("sk-upgrade-full-key-1234"));

        let snap = coord.snapshot();
        assert_eq!(snap.authorized_agent_count, 4);
        let codex_row = snap.rows.iter().find(|r| r.id == ComponentId::Codex).unwrap();
        assert!(codex_row.installed && !codex_row.needs_upgrade);
        assert_eq!(codex_row.selected_model.as_deref(), Some("gpt-6.3-astra"));
        let grok_row = snap.rows.iter().find(|r| r.id == ComponentId::Grok).unwrap();
        assert_eq!(grok_row.status, StepStatus::Pending);
        assert!(!grok_row.installed);
        assert_eq!(grok_row.selected_model.as_deref(), Some("grok-4.7"));
        assert!(snap.rows.iter().find(|r| r.id == ComponentId::Ccswitch).unwrap().needs_upgrade);
        assert!(snap.rows.iter().find(|r| r.id == ComponentId::Orca).unwrap().needs_upgrade);

        // 2. 账号未开放 Grok 权限：Grok 优雅标记 Skipped，不阻塞其他组件
        let no_grok_catalog = json!({
            "data": [
                { "id": "gpt-6.3-astra", "family": "gpt", "tools": ["Codex CLI"] },
                { "id": "claude-sonnet-5-5", "family": "claude", "tools": ["Claude Code"] },
                { "id": "gemini-4-carbon", "family": "gemini", "tools": ["Antigravity CLI"] }
            ]
        });
        let no_grok_plan = models::plan_models_from_catalog(&no_grok_catalog).unwrap();
        coord.apply_model_plan_with_secret(no_grok_plan, Some("sk-upgrade-nogrok-1234"));
        let snap2 = coord.snapshot();
        assert_eq!(snap2.authorized_agent_count, 3);
        let grok_skipped = snap2.rows.iter().find(|r| r.id == ComponentId::Grok).unwrap();
        assert_eq!(grok_skipped.status, StepStatus::Skipped);
        assert_eq!(grok_skipped.selected_model, None);
    }

    #[test]
    fn builds_readonly_pending_confirm_notice_with_structured_items() {
        let mut manifest_components = BTreeMap::new();
        manifest_components.insert(
            ComponentId::Ccswitch,
            crate::bundle::BundledArtifact {
                id: "ccswitch".into(),
                title: "CC Switch".into(),
                kind: "desktop".into(),
                version: "4.1.0".into(),
                minimum_version: "4.1.0".into(),
                format: "msi".into(),
                relative_path: String::new(),
                filename: String::new(),
                sha256: "0".repeat(64),
                size: 0,
                compression: String::new(),
                compressed_sha256: String::new(),
                compressed_size: 0,
                upstream_url: String::new(),
                companions: Vec::new(),
            },
        );
        let manifest = crate::bundle::BundleManifest {
            schema_version: 1,
            target: "windows-x64".into(),
            mode: BundleMode::Thin,
            stub: false,
            download_base_url: None,
            components: manifest_components,
        };
        let persisted = SetupStateFile {
            managed_lifecycle: ManagedLifecycle::Active,
            applied_config_revision: 5,
            ..SetupStateFile::default()
        };
        let make_row = |id: ComponentId, installed: bool, needs_upgrade: bool| ComponentRow {
            id,
            title: id.title(),
            kind: if id.is_cli() { "cli" } else { "desktop" },
            status: StepStatus::Pending,
            installed,
            installed_version: installed.then(|| "1.0.0".into()),
            needs_upgrade,
            upgrade_reason: None,
            has_original_config: false,
            config_mode: None,
            active_provider_id: None,
            active_provider_name: None,
            providers: Vec::new(),
            version: None,
            selected_model: None,
            progress_percent: None,
            install_path: None,
            detail: String::new(),
            model_probes: Vec::new(),
        };
        let rows = vec![
            make_row(ComponentId::Ccswitch, true, true),
            make_row(ComponentId::Grok, false, false),
        ];

        // 存在配置修订、组件升级、新授权 CLI 与 tm-media 待同步时，生成 PendingConfirm 结构化提示
        let notice = SetupCoordinator::build_pending_confirm_notice(
            "0.6.0",
            "0.6.1",
            &persisted,
            &[ComponentId::Codex, ComponentId::Grok],
            &rows,
            &manifest,
            tm_media::TmMediaPendingKind::Install,
        )
        .expect("should emit pendingConfirm notice");
        assert_eq!(notice.reconcile_status, ReconcileStatus::PendingConfirm);
        assert_eq!(notice.title, "新功能待同步");
        assert_eq!(notice.summary, "新功能待同步");
        assert!(!notice.title.contains("发现新版本"));
        assert!(notice.items.iter().any(|s| s.contains("Grok 4.7")));
        assert!(notice.items.iter().any(|s| s.contains("CC Switch 至 v4.1.0")));
        assert!(notice.items.iter().any(|s| s.contains("新增支持 Grok Build")));
        assert!(
            notice
                .items
                .iter()
                .any(|s| s == "内置统一媒体工具（支持对话直接生图与生视频）")
        );
        assert!(!notice.items.iter().any(|s| s.contains("config.toml")));

        // 本地已有旧版 tm-media 二进制仅需升级时，文案精准提示升级统一媒体工具
        let up_to_date = SetupStateFile {
            managed_lifecycle: ManagedLifecycle::Active,
            applied_config_revision: CURRENT_CONFIG_REVISION,
            ..SetupStateFile::default()
        };
        let upgrade_only = SetupCoordinator::build_pending_confirm_notice(
            "0.6.1",
            "0.6.1",
            &up_to_date,
            &[ComponentId::Codex],
            &[make_row(ComponentId::Codex, true, false)],
            &manifest,
            tm_media::TmMediaPendingKind::Upgrade,
        )
        .expect("should emit pendingConfirm notice for tm-media upgrade");
        assert_eq!(upgrade_only.title, "新功能待同步");
        assert_eq!(upgrade_only.summary, "新功能待同步");
        assert_eq!(
            upgrade_only.items,
            vec!["升级内置统一媒体工具（优化生图与生视频体验）".to_string()]
        );

        // 全部已最新时返回 None，不打扰用户
        let none_notice = SetupCoordinator::build_pending_confirm_notice(
            "0.6.1",
            "0.6.1",
            &up_to_date,
            &[ComponentId::Codex],
            &[make_row(ComponentId::Codex, true, false)],
            &manifest,
            tm_media::TmMediaPendingKind::None,
        );
        assert!(none_notice.is_none());
    }
}



