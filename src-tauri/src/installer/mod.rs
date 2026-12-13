pub mod ccswitch;
pub mod cli;
pub mod desktop;
pub mod env;
pub mod preflight;
pub mod verify;

use crate::auth::{self, EmailLoginRequest, LoginErrorPayload};
use crate::bundle::downloader::DownloadProgress;
use crate::bundle::{sha256_file, BundleMode, BundledArtifact, ComponentId, OfflineBundle};
use crate::credential;
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::doctor::{self, ComponentProgressBrief, FaultContext, MAX_REPAIR_ROUNDS};
use crate::feedback::{self, FeedbackReceipt, FeedbackRequest, FeedbackStage};
use crate::models::{self, AgentModelPlan, ModelPlan};
use desktop::{DesktopInspection, DetectedDesktopApp};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 实际安装流水线与界面展示顺序：先 3 个编程助手 CLI，再配置工具 CC Switch，最后桌面工作台 Orca。
const PIPELINE_ORDER: [ComponentId; 5] = [
    ComponentId::Codex,
    ComponentId::Claude,
    ComponentId::Agy,
    ComponentId::Ccswitch,
    ComponentId::Orca,
];

const MAX_PROBE_FALLBACK_MODELS: usize = 3;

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
    pub version: Option<String>,
    pub selected_model: Option<String>,
    pub progress_percent: Option<u8>,
    pub install_path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupSnapshot {
    pub connected: bool,
    pub account_email: Option<String>,
    pub masked_key: Option<String>,
    pub plan_ready: bool,
    pub authorized_agent_count: usize,
    pub target: String,
    pub bundle_mode: BundleMode,
    pub install_orca: bool,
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

struct InnerState {
    running: bool,
    install_orca: bool,
    started_at: u64,
    finished_at: u64,
    active_plan: Option<ModelPlan>,
    rows: BTreeMap<ComponentId, ComponentRow>,
    installed_paths: BTreeMap<ComponentId, PathBuf>,
}

pub struct SetupCoordinator {
    pub bundle: OfflineBundle,
    pub log: Diagnostics,
    gate: tokio::sync::Mutex<()>,
    state: Arc<Mutex<InnerState>>,
}

impl SetupCoordinator {
    pub fn new(bundle: OfflineBundle) -> Self {
        Self::with_diagnostics(bundle, Diagnostics::default())
    }

    pub fn with_diagnostics(bundle: OfflineBundle, log: Diagnostics) -> Self {
        let rows = Self::initial_rows(&bundle);
        Self {
            bundle,
            log,
            gate: tokio::sync::Mutex::new(()),
            state: Arc::new(Mutex::new(InnerState {
                running: false,
                install_orca: true,
                started_at: 0,
                finished_at: 0,
                active_plan: None,
                rows,
                installed_paths: BTreeMap::new(),
            })),
        }
    }

    fn initial_rows(bundle: &OfflineBundle) -> BTreeMap<ComponentId, ComponentRow> {
        let mut rows = BTreeMap::new();
        for id in ComponentId::ALL {
            let version = bundle
                .manifest
                .components
                .get(&id)
                .map(|c| c.version.clone());
            rows.insert(
                id,
                ComponentRow {
                    id,
                    title: id.title(),
                    kind: if id.is_cli() { "cli" } else { "desktop" },
                    status: StepStatus::Pending,
                    version,
                    selected_model: None,
                    progress_percent: None,
                    install_path: None,
                    detail: if id.is_cli() {
                        "连接密钥后自动配置".into()
                    } else {
                        "准备就绪".into()
                    },
                },
            );
        }
        rows
    }

    pub fn snapshot(&self) -> SetupSnapshot {
        let key_opt = credential::load_api_key().ok().flatten();
        let masked_key = key_opt.as_ref().map(|k| credential::mask_key(k));
        let account_email = if key_opt.is_some() {
            credential::load_account_email()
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
        let rows_vec: Vec<ComponentRow> = PIPELINE_ORDER
            .iter()
            .filter_map(|id| guard.rows.get(id).cloned())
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
        let install_dir = preflight::managed_bin_dir()
            .ok()
            .map(|p| p.display().to_string());
        SetupSnapshot {
            connected: masked_key.is_some(),
            account_email,
            masked_key,
            plan_ready,
            authorized_agent_count,
            target: self.bundle.manifest.target.clone(),
            bundle_mode: self.bundle.manifest.mode,
            install_orca: guard.install_orca,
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

    /// 切换是否安装可选的 Orca 桌面工作台（取消勾选可为纯 CLI 用户省去约 216 MB 下载流量）。
    pub fn set_install_orca(&self, enabled: bool) -> Result<SetupSnapshot, String> {
        {
            let mut guard = self.state.lock().unwrap();
            if guard.running {
                return Err("安装流程正在执行中，无法切换 Orca 安装选项".into());
            }
            guard.install_orca = enabled;
            if let Some(row) = guard.rows.get_mut(&ComponentId::Orca) {
                if !enabled {
                    row.status = StepStatus::Skipped;
                    row.progress_percent = None;
                    row.detail = "已跳过安装".into();
                } else {
                    row.status = StepStatus::Pending;
                    row.progress_percent = None;
                    row.detail = "准备就绪".into();
                }
            }
        }
        Ok(self.snapshot())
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
        let plan = models::verify_key_and_plan(&auth_res.api_key, &self.log)
            .await
            .map_err(|msg| {
                if msg.contains("额度") || msg.contains("余额") {
                    LoginErrorPayload::with_action("INSUFFICIENT_QUOTA", msg, "/console/center")
                } else {
                    LoginErrorPayload::new("GATEWAY_VERIFY_FAILED", msg)
                }
            })?;

        credential::save_api_key(&auth_res.api_key)
            .map_err(|msg| LoginErrorPayload::new("OTHER", msg))?;
        credential::save_account_email(&auth_res.email);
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
        let plan = models::verify_key_and_plan(&validated, &self.log).await?;
        credential::delete_account_email();
        credential::save_api_key(&validated)?;
        self.apply_model_plan_with_secret(plan, Some(&validated));
        self.log
            .record("API Key 已通过网关鉴权并加密保存至系统凭据存储", Some(&validated));
        Ok(self.snapshot())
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
            {
                return;
            }
        }
        if let Ok(plan) = models::verify_key_and_plan(&stored, &self.log).await {
            self.apply_model_plan_with_secret(plan, Some(&stored));
        }
    }

    pub fn disconnect_key(&self) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请待完成后再退出账号".to_string())?;
        credential::delete_api_key()?;
        self.log.clear_models_and_tasks();
        {
            let mut guard = self.state.lock().unwrap();
            guard.active_plan = None;
            guard.started_at = 0;
            guard.finished_at = 0;
            guard.rows = Self::initial_rows(&self.bundle);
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
        let mut desktop_hints: BTreeMap<ComponentId, (Option<String>, String, Option<String>)> =
            BTreeMap::new();
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            if let Some(meta) = self.bundle.manifest.components.get(&id) {
                // CC Switch 采用稳定版下限策略；Orca 追踪最新稳定版，确保用户获得最新 Orca 体验
                let floor = if id == ComponentId::Orca {
                    meta.version.as_str()
                } else {
                    meta.minimum_version.as_str()
                };
                let hint = match desktop::inspect_installed_desktop(id, floor) {
                    DesktopInspection::Satisfied(app) => {
                        let ver = app.raw_version.unwrap_or_else(|| meta.version.clone());
                        let dir = display_install_location(id, &app.executable);
                        (
                            Some(ver.clone()),
                            format!("本机已安装 v{ver}，将直接使用"),
                            Some(dir),
                        )
                    }
                    DesktopInspection::NeedsUpgrade { .. } => (
                        Some(meta.version.clone()),
                        format!("将更新至 v{}", meta.version),
                        None,
                    ),
                    DesktopInspection::Missing => (
                        Some(meta.version.clone()),
                        "待安装".into(),
                        None,
                    ),
                };
                desktop_hints.insert(id, hint);
            }
        }

        let mut guard = self.state.lock().unwrap();
        let install_orca = guard.install_orca;
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            if let Some(row) = guard.rows.get_mut(&id) {
                row.selected_model = None;
                row.progress_percent = None;
                if id == ComponentId::Orca && !install_orca {
                    row.status = StepStatus::Skipped;
                    row.detail = "已跳过安装".into();
                    continue;
                }
                row.status = StepStatus::Pending;
                if let Some((ver, detail, path)) = desktop_hints.remove(&id) {
                    row.version = ver;
                    row.detail = detail;
                    if path.is_some() {
                        row.install_path = path;
                    }
                }
            }
        }

        for id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
            let bundled_ver = self
                .bundle
                .manifest
                .components
                .get(&id)
                .map(|c| c.version.clone());
            if let (Some(row), Some(agent_plan)) = (guard.rows.get_mut(&id), plan.plan_for(id)) {
                row.version = bundled_ver;
                if agent_plan.authorized {
                    let model = agent_plan.preferred_model.clone().unwrap_or_default();
                    row.status = StepStatus::Pending;
                    row.selected_model = Some(model);
                    row.detail = format!("已开通（{} 个可用模型）", agent_plan.candidate_count);
                } else {
                    row.status = StepStatus::Skipped;
                    row.selected_model = None;
                    row.detail = "当前密钥未包含，已跳过".into();
                }
            }
        }

        let doctor_model_ref = plan.doctor_model.as_deref();
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            self.log.record_component_models(
                id.as_str(),
                doctor_model_ref.map(|_| "gpt"),
                doctor_model_ref,
                None,
                active_secret,
            );
        }
        for (id, family) in [
            (ComponentId::Codex, "gpt"),
            (ComponentId::Claude, "claude"),
            (ComponentId::Agy, "gemini"),
        ] {
            let client_model = plan
                .plan_for(id)
                .and_then(|p| p.preferred_model.as_deref());
            self.log.record_component_models(
                id.as_str(),
                Some(family),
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
            row.detail = detail.into();
        }
    }

    fn update_row_model(&self, id: ComponentId, model: String) {
        let mut guard = self.state.lock().unwrap();
        if let Some(row) = guard.rows.get_mut(&id) {
            row.selected_model = Some(model);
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
            if version.is_some() {
                row.version = version;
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
            for cli_id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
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
                return Ok(());
            }
        }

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
        Ok(())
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
        self.log.record(
            format!("已恢复客户端原始配置备份并切回原有 CC Switch 供应商（共还原 {count} 项）"),
            None,
        );
        Ok(self.snapshot())
    }

    pub async fn run_full_install(&self) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请勿重复启动".to_string())?;

        let api_key = credential::load_api_key()?
            .ok_or_else(|| "请先登录 Token Matrix 账号".to_string())?;

        self.log.clear_last_task();
        {
            let mut s = self.state.lock().unwrap();
            s.running = true;
            s.started_at = now_ms();
            s.finished_at = 0;
        }

        let result = self.execute_pipeline(&api_key).await;

        {
            let mut s = self.state.lock().unwrap();
            s.running = false;
            s.finished_at = now_ms();
        }

        if let Err(err) = &result {
            self.log.record(format!("[中止] {err}"), Some(&api_key));
            if self.log.last_task().is_none() {
                self.log.record_task_summary(
                    DoctorTaskRecord {
                        component: "installer".into(),
                        stage: "pipeline".into(),
                        deterministic_error: err.clone(),
                        doctor_triggered: false,
                        doctor_model: self
                            .state
                            .lock()
                            .unwrap()
                            .active_plan
                            .as_ref()
                            .and_then(|p| p.doctor_model.clone()),
                        outcome: "pipeline_failed".into(),
                        exit_code: None,
                        elapsed_ms: 0,
                        summary: err.clone(),
                    },
                    Some(&api_key),
                );
            }
        }

        let snap = self.snapshot();
        self.spawn_auto_install_report(&api_key, &snap, result.as_ref().err().map(String::as_str));

        result?;
        Ok(snap)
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
            api_key_override: None,
        };
        (req, FeedbackStage::Failed, elapsed_seconds)
    }

    fn spawn_auto_install_report(
        &self,
        api_key: &str,
        snap: &SetupSnapshot,
        pipeline_err: Option<&str>,
    ) {
        if self.bundle.manifest.stub && std::env::var_os("TOKEN_MATRIX_GATEWAY_URL").is_none() {
            return;
        }
        let (mut req, stage, elapsed_seconds) = self.build_auto_install_report(snap, pipeline_err);
        req.api_key_override = Some(api_key.to_owned());
        let log = self.log.clone();
        let secret = api_key.to_owned();
        tokio::spawn(async move {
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
        });
    }

    async fn ensure_active_plan(&self, api_key: &str) -> Result<ModelPlan, String> {
        let fp = credential::key_fingerprint(api_key);
        {
            let guard = self.state.lock().unwrap();
            if let Some(existing) = &guard.active_plan {
                if existing.key_fingerprint == fp {
                    return Ok(existing.clone());
                }
            }
        }

        match models::verify_key_and_plan(api_key, &self.log).await {
            Ok(plan) => {
                self.apply_model_plan(plan.clone());
                Ok(plan)
            }
            Err(err) if self.bundle.manifest.stub && std::env::var_os("TOKEN_MATRIX_GATEWAY_URL").is_none() => {
                self.log.record(
                    format!(
                        "[开发占位] 网关未连接 ({err})，在 --stub 模式下使用本地模拟模型规划"
                    ),
                    Some(api_key),
                );
                let fallback = ModelPlan {
                    key_fingerprint: fp,
                    total_models: 3,
                    families: vec!["gpt".into(), "claude".into(), "gemini".into()],
                    codex: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("gpt-5.2-codex".into()),
                        candidate_count: 1,
                        candidate_models: vec!["gpt-5.2-codex".into()],
                    },
                    claude: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("claude-sonnet-4-5".into()),
                        candidate_count: 1,
                        candidate_models: vec!["claude-sonnet-4-5".into()],
                    },
                    agy: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("gemini-2.5-pro".into()),
                        candidate_count: 1,
                        candidate_models: vec!["gemini-2.5-pro".into()],
                    },
                    doctor_model: Some("gpt-5.2-codex".into()),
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
        let plan = self.ensure_active_plan(api_key).await?;
        let doctor_model = plan.doctor_model.as_deref();

        // 开发占位包模式：按新流水线顺序核验清单 SHA-256，未授权 Agent 与取消勾选的 Orca 保持 Skipped。
        if self.bundle.manifest.stub {
            preflight::prepare_managed_bin_dir(&bin_dir)?;
            let install_orca = self.state.lock().unwrap().install_orca;
            self.log.record(
                "当前为开发占位包 (--stub)，按模型授权规划执行清单校验",
                Some(api_key),
            );
            for id in PIPELINE_ORDER {
                if id == ComponentId::Orca && !install_orca {
                    self.update_row(id, StepStatus::Skipped, "已跳过安装");
                    continue;
                }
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

        // 阶段 0A（最高优先级基石）：优先确保受管目录与 Codex CLI 本身就绪，作为后续一切异常的 AI 自愈大脑
        if let Err(err) = preflight::prepare_managed_bin_dir(&bin_dir) {
            if let Some(doc_model) = doctor_model {
                let fault = self.build_fault_context(
                    ComponentId::Codex,
                    "preflight",
                    format!("创建并确保受管工具目录 {} 可写", bin_dir.display()),
                    vec![format!("目录 {} 存在且当前用户具备创建/写入权限", bin_dir.display())],
                    err.clone(),
                    None,
                    None,
                    &bin_dir,
                    &home,
                );
                let bin_dir_c = bin_dir.clone();
                doctor::repair_with_codex_loop(
                    &self.bundle,
                    fault,
                    api_key,
                    doc_model,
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

        let install_orca = self.state.lock().unwrap().install_orca;
        for id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
            if !plan.is_agent_authorized(id) {
                self.update_row(id, StepStatus::Skipped, "当前密钥未包含，已跳过");
            }
        }
        if !install_orca {
            self.update_row(ComponentId::Orca, StepStatus::Skipped, "已跳过安装");
            self.log
                .record("已按用户选择跳过 Orca 桌面工作台下载与安装", Some(api_key));
        }

        // 先行保证 Codex CLI 完成下载、落盘与版本自检（含 3 次退避重试 + 原地沙箱多轮 AI 自愈），
        // 确保后续任意阶段出现任何异常都有可用的 Codex AI 兜底排障。
        let codex_bin = if plan.is_agent_authorized(ComponentId::Codex) {
            let pre_codex = self
                .preload_cli_artifact_with_retries(
                    ComponentId::Codex,
                    true,
                    &bin_dir,
                    &home,
                    api_key,
                    doctor_model,
                    3,
                )
                .await;
            self.install_preloaded_cli(
                ComponentId::Codex,
                pre_codex,
                &bin_dir,
                &home,
                api_key,
                doctor_model,
            )
            .await
        } else {
            None
        };

        // 前置联动预检：检查 CC Switch 运行态、旧版升级冲突与 PROXY_MANAGED 本地代理占位符
        let ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        if let Some(cc_meta) = self.bundle.manifest.components.get(&ComponentId::Ccswitch) {
            if ccswitch_running
                && matches!(
                    desktop::inspect_installed_desktop(ComponentId::Ccswitch, &cc_meta.minimum_version),
                    DesktopInspection::NeedsUpgrade { .. }
                )
            {
                let err_msg = format!(
                    "检测到本机已安装的旧版 CC Switch 正在后台运行，低于最低要求 v{}，需退出后才能覆盖升级",
                    cc_meta.minimum_version
                );
                if let Some(doc_model) = doctor_model {
                    let fault = self.build_fault_context(
                        ComponentId::Ccswitch,
                        "preflight_ccswitch",
                        "安全关闭正在后台运行的旧版 CC Switch 进程以便完成无损覆盖升级".into(),
                        vec!["CC Switch 后台进程已退出且无残留进程锁".into()],
                        err_msg.clone(),
                        None,
                        None,
                        &bin_dir,
                        &home,
                    );
                    doctor::repair_with_codex_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        doc_model,
                        &self.log,
                        || self.progress_briefs(),
                        |r, max| {
                            self.update_row(
                                ComponentId::Ccswitch,
                                StepStatus::Healing,
                                format!("正在处理旧版进程冲突 ({r}/{max})..."),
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
        let ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        let proxy_state = match ccswitch::ensure_ccswitch_safe_for_sync(&home, ccswitch_running) {
            Ok(st) => st,
            Err(err_msg) => {
                if let Some(doc_model) = doctor_model {
                    let fault = self.build_fault_context(
                        ComponentId::Ccswitch,
                        "preflight_proxy",
                        "安全退出启用了 PROXY_MANAGED 本地代理的 CC Switch 或关闭本地代理，解除配置同步阻塞".into(),
                        vec!["CC Switch 代理接管已解除，允许安全写入直连配置".into()],
                        err_msg.clone(),
                        None,
                        None,
                        &bin_dir,
                        &home,
                    );
                    let home_c = home.clone();
                    doctor::repair_with_codex_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        doc_model,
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
        if !ccswitch_running && proxy_state.is_active_or_residual() {
            self.log.record(
                format!(
                    "[CC Switch 预检] 检测到上次未清理的本地代理占位符 (PROXY_MANAGED: {}) 且 CC Switch 未运行，将在配置阶段自动隔离修复",
                    proxy_state.affected_clients().join(", ")
                ),
                Some(api_key),
            );
        }

        // 阶段 0B：并行预下载其余组件（Claude Code + Antigravity CLI + CC Switch + 若勾选则含 Orca）
        let (pre_claude, pre_agy, pre_ccswitch, pre_orca) = tokio::join!(
            self.preload_cli_artifact_with_retries(
                ComponentId::Claude,
                plan.is_agent_authorized(ComponentId::Claude),
                &bin_dir,
                &home,
                api_key,
                doctor_model,
                1,
            ),
            self.preload_cli_artifact_with_retries(
                ComponentId::Agy,
                plan.is_agent_authorized(ComponentId::Agy),
                &bin_dir,
                &home,
                api_key,
                doctor_model,
                1,
            ),
            self.preload_desktop_artifact(
                ComponentId::Ccswitch,
                true,
                &bin_dir,
                &home,
                api_key,
                doctor_model,
            ),
            self.preload_desktop_artifact(
                ComponentId::Orca,
                install_orca,
                &bin_dir,
                &home,
                api_key,
                doctor_model,
            ),
        );

        // 阶段 1：安装其余已授权 CLI（各自独立容错 + 多轮 AI 自愈，单个异常不阻塞其余组件）
        let (claude_bin, agy_bin) = tokio::join!(
            self.install_preloaded_cli(
                ComponentId::Claude,
                pre_claude,
                &bin_dir,
                &home,
                api_key,
                doctor_model,
            ),
            self.install_preloaded_cli(
                ComponentId::Agy,
                pre_agy,
                &bin_dir,
                &home,
                api_key,
                doctor_model,
            ),
        );

        if codex_bin.is_some() || claude_bin.is_some() || agy_bin.is_some() {
            if let Err(err) = env::ensure_user_path(&bin_dir) {
                let mut healed_path = false;
                if let Some(doc_model) = doctor_model {
                    let fault = self.build_fault_context(
                        ComponentId::Codex,
                        "ensure_path",
                        format!("将受管工具目录 {} 持久化加入当前用户 PATH 环境变量", bin_dir.display()),
                        vec![format!("用户 PATH 已包含 {} 且 env::ensure_user_path 成功返回", bin_dir.display())],
                        err.clone(),
                        None,
                        None,
                        &bin_dir,
                        &home,
                    );
                    let bd = bin_dir.clone();
                    if doctor::repair_with_codex_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        doc_model,
                        &self.log,
                        || self.progress_briefs(),
                        |_, _| {},
                        |_| {
                            let bd = bd.clone();
                            async move { env::ensure_user_path(&bd) }
                        },
                    )
                    .await
                    .is_ok()
                    {
                        healed_path = true;
                        self.log
                            .record("经 AI 自愈完成用户 PATH 持久化注入与环境广播", Some(api_key));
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
                    .record("已完成用户 PATH 持久化注入与环境广播", Some(api_key));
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
                doctor_model,
            )
            .await;

        let mut selection = plan.to_agent_selection();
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
                if let Some(doc_model) = doctor_model {
                    let fault = self.build_fault_context(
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
                    );
                    let home_c = home.clone();
                    let sel_c = selection.clone();
                    let key_c = api_key.to_owned();
                    doctor::repair_with_codex_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        doc_model,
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
                if seed_summary.cleaned_orphan_proxy {
                    self.log.record(
                        "[CC Switch 自愈] 已隔离备份并清理残留的本地代理占位符 (PROXY_MANAGED)，恢复直连配置",
                        Some(api_key),
                    );
                }
                if seed_summary.ccswitch_was_running {
                    self.log.record(
                        "已完成配置落盘（检测到 CC Switch 正在运行，重新打开其主窗口即可刷新供应商列表）",
                        Some(api_key),
                    );
                } else {
                    self.log.record(
                        "已完成 CC Switch 与各已授权编程助手配置落盘",
                        Some(api_key),
                    );
                }
                true
            }
            Err(err) => {
                self.log.record_task_summary(
                    DoctorTaskRecord {
                        component: ComponentId::Ccswitch.as_str().to_owned(),
                        stage: "seed_config".into(),
                        deterministic_error: err.clone(),
                        doctor_triggered: doctor_model.is_some(),
                        doctor_model: plan.doctor_model.clone(),
                        outcome: "seed_failed".into(),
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
                ] {
                    if bin_opt.is_some() {
                        self.update_row(id, StepStatus::Failed, "配置写入失败");
                    }
                }
                false
            }
        };

        // 阶段 3：对安装成功的已授权 CLI 并发执行连接自检（主模型异常自动切换备用模型；若仍失败则由 Codex AI 多轮排障复验）
        if config_seeded {
            for (id, bin_opt) in [
                (ComponentId::Codex, &codex_bin),
                (ComponentId::Claude, &claude_bin),
                (ComponentId::Agy, &agy_bin),
            ] {
                if bin_opt.is_some() {
                    self.update_row(id, StepStatus::Verifying, "正在检查连接...");
                }
            }

            let codex_candidates = Self::agent_candidates(&plan.codex);
            let claude_candidates = Self::agent_candidates(&plan.claude);
            let agy_candidates = Self::agent_candidates(&plan.agy);

            let (p_codex, p_claude, p_agy) = tokio::join!(
                self.probe_cli_with_fallback(
                    ComponentId::Codex,
                    codex_bin.as_deref(),
                    api_key,
                    &codex_candidates,
                    &home,
                ),
                self.probe_cli_with_fallback(
                    ComponentId::Claude,
                    claude_bin.as_deref(),
                    api_key,
                    &claude_candidates,
                    &home,
                ),
                self.probe_cli_with_fallback(
                    ComponentId::Agy,
                    agy_bin.as_deref(),
                    api_key,
                    &agy_candidates,
                    &home,
                ),
            );

            let mut selection_updated = false;
            let probe_items: [(
                ComponentId,
                Option<&std::path::Path>,
                &[String],
                Option<Result<(verify::ProbeOutcome, Option<String>, bool), verify::ProbeFailure>>,
            ); 3] = [
                (ComponentId::Codex, codex_bin.as_deref(), &codex_candidates, p_codex),
                (ComponentId::Claude, claude_bin.as_deref(), &claude_candidates, p_claude),
                (ComponentId::Agy, agy_bin.as_deref(), &agy_candidates, p_agy),
            ];

            for (id, bin_opt, candidates, maybe_res) in probe_items {
                let Some(res) = maybe_res else {
                    continue;
                };
                let final_res = match res {
                    Ok(ok) => Ok(ok),
                    Err(failure) => {
                        if let (Some(doc_model), Some(bin_path)) = (doctor_model, bin_opt) {
                            let cfg_hint = match id {
                                ComponentId::Codex => home.join(".codex").join("config.toml"),
                                ComponentId::Claude => home.join(".claude").join("settings.json"),
                                ComponentId::Agy => {
                                    home.join(".gemini").join("config").join("config.json")
                                }
                                _ => home.clone(),
                            };
                            let fault = self.build_fault_context(
                                id,
                                "verify_probe",
                                format!(
                                    "排查并修复本机阻碍 {} 正常连接 Token Matrix 并回复口令的环境/配置/运行库问题",
                                    id.title()
                                ),
                                vec![
                                    format!("{} 配置文件 {} 有效且指向 Token Matrix 网关", id.title(), cfg_hint.display()),
                                    format!("独立探针调用 {} 可正常通过真实模型口令校验", id.title()),
                                ],
                                format!(
                                    "{} | detail={}",
                                    failure.user_message, failure.diagnostic_detail
                                ),
                                Some(bin_path.to_path_buf()),
                                self.bundle
                                    .manifest
                                    .components
                                    .get(&id)
                                    .map(|m| m.sha256.clone()),
                                &bin_dir,
                                &home,
                            );
                            let cands = candidates.to_vec();
                            let bin_owned = bin_path.to_path_buf();
                            let home_c = home.clone();
                            let key_c = api_key.to_owned();
                            let healed = doctor::repair_with_codex_loop(
                                &self.bundle,
                                fault,
                                api_key,
                                doc_model,
                                &self.log,
                                || self.progress_briefs(),
                                |r, max| {
                                    self.update_row(
                                        id,
                                        StepStatus::Healing,
                                        format!("正在自动处理连接异常 ({r}/{max})..."),
                                    );
                                },
                                |_| {
                                    let bin_p = bin_owned.clone();
                                    let hc = home_c.clone();
                                    let kc = key_c.clone();
                                    let cands_c = cands.clone();
                                    async move {
                                        match self
                                            .probe_cli_with_fallback(
                                                id,
                                                Some(bin_p.as_path()),
                                                &kc,
                                                &cands_c,
                                                &hc,
                                            )
                                            .await
                                        {
                                            Some(Ok(val)) => Ok(val),
                                            Some(Err(f)) => Err(format!(
                                                "{} | {}",
                                                f.user_message, f.diagnostic_detail
                                            )),
                                            None => Err("未找到待验证的客户端程序".into()),
                                        }
                                    }
                                },
                            )
                            .await;
                            match healed {
                                Ok(ok) => Ok(ok),
                                Err(heal_err) => Err(verify::ProbeFailure {
                                    user_message: failure.user_message,
                                    diagnostic_detail: format!(
                                        "{} | ai_repair={heal_err}",
                                        failure.diagnostic_detail
                                    ),
                                    exit_code: failure.exit_code,
                                    elapsed_ms: failure.elapsed_ms,
                                }),
                            }
                        } else {
                            Err(failure)
                        }
                    }
                };

                match final_res {
                    Ok((outcome, verified_model, switched)) => {
                        self.log.write_stage(
                            "INFO",
                            "verify.probe",
                            format!(
                                "component={} model={} switched={} outcome=ok elapsedMs={} stdoutB={} stderrB={}",
                                id.as_str(),
                                verified_model.as_deref().unwrap_or("default"),
                                switched,
                                outcome.elapsed_ms,
                                outcome.stdout_bytes,
                                outcome.stderr_bytes
                            ),
                            Some(api_key),
                        );
                        if let Some(m) = verified_model {
                            if switched {
                                selection_updated = true;
                                match id {
                                    ComponentId::Codex => {
                                        selection.codex_model = Some(m.clone());
                                        selection
                                            .codex_models
                                            .retain(|x| !x.eq_ignore_ascii_case(&m));
                                        selection.codex_models.insert(0, m.clone());
                                    }
                                    ComponentId::Claude => selection.claude_model = Some(m.clone()),
                                    ComponentId::Agy => selection.agy_model = Some(m.clone()),
                                    _ => {}
                                }
                                self.update_row_model(id, m.clone());
                                self.log.record(
                                    format!(
                                        "[验证切换] {} 主模型暂不可用，已自动切换并验证可用模型 {}",
                                        id.title(),
                                        m
                                    ),
                                    Some(api_key),
                                );
                            }
                        }
                        self.update_row(id, StepStatus::Ready, "已完成，可直接使用");
                    }
                    Err(failure) => {
                        self.log.record_task_summary(
                            DoctorTaskRecord {
                                component: id.as_str().to_owned(),
                                stage: "verify_probe".into(),
                                deterministic_error: failure.user_message.clone(),
                                doctor_triggered: doctor_model.is_some(),
                                doctor_model: plan.doctor_model.clone(),
                                outcome: "probe_failed".into(),
                                exit_code: failure.exit_code,
                                elapsed_ms: failure.elapsed_ms,
                                summary: failure.diagnostic_detail.clone(),
                            },
                            Some(api_key),
                        );
                        self.update_row(id, StepStatus::Failed, "连接检查未通过");
                        self.log.record(
                            format!(
                                "[验证提示] {} ({}ms): {}",
                                id.title(),
                                failure.elapsed_ms,
                                failure.user_message
                            ),
                            Some(api_key),
                        );
                    }
                }
            }

            if selection_updated {
                let ccswitch_running_now =
                    desktop::is_desktop_process_running(ComponentId::Ccswitch);
                if let Err(err) = ccswitch::seed_silent_configuration_with_state(
                    &home,
                    api_key,
                    &selection,
                    ccswitch_running_now,
                ) {
                    self.log.record(
                        format!("[配置提示] 回写已验证的备用默认模型失败: {err}"),
                        Some(api_key),
                    );
                } else {
                    self.log.record(
                        "已将验证通过的可用默认模型同步写入客户端与 CC Switch 配置",
                        Some(api_key),
                    );
                }
            }
        }

        // 阶段 4（最后）：安装 Orca 桌面工作台（直接复用阶段 0 并行下载的安装包，异常不影响前面已就绪的 CLI 与 CC Switch）
        if install_orca {
            let _ = self
                .install_preloaded_desktop(
                    ComponentId::Orca,
                    pre_orca,
                    &bin_dir,
                    &home,
                    api_key,
                    doctor_model,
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
    fn build_fault_context(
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
        }
    }

    fn agent_candidates(plan: &AgentModelPlan) -> Vec<String> {
        if !plan.candidate_models.is_empty() {
            return plan.candidate_models.clone();
        }
        plan.preferred_model.clone().into_iter().collect()
    }

    async fn probe_cli_with_fallback(
        &self,
        id: ComponentId,
        bin: Option<&std::path::Path>,
        api_key: &str,
        candidates: &[String],
        home: &std::path::Path,
    ) -> Option<Result<(verify::ProbeOutcome, Option<String>, bool), verify::ProbeFailure>> {
        let bin = bin?;
        let attempt_models: Vec<Option<&str>> = if candidates.is_empty() {
            vec![None]
        } else {
            candidates
                .iter()
                .take(MAX_PROBE_FALLBACK_MODELS)
                .map(|m| Some(m.as_str()))
                .collect()
        };

        let mut last_err: Option<verify::ProbeFailure> = None;
        for (idx, model_opt) in attempt_models.iter().enumerate() {
            if idx > 0 {
                self.update_row(
                    id,
                    StepStatus::Verifying,
                    format!(
                        "切换备用模型 {} 检查中...",
                        model_opt.unwrap_or("默认")
                    ),
                );
            }
            match verify::probe_agent_connection(id, bin, Some(api_key), *model_opt, home).await {
                Ok(outcome) => {
                    return Some(Ok((outcome, model_opt.map(str::to_owned), idx > 0)));
                }
                Err(failure) => {
                    let has_next = idx + 1 < attempt_models.len();
                    if has_next && verify::should_try_fallback_model(&failure) {
                        let next_model = attempt_models[idx + 1].unwrap_or("默认");
                        self.log.record(
                            format!(
                                "[验证切换] {} 模型 {} 暂不可用（{}），尝试备用模型 {}",
                                id.title(),
                                model_opt.unwrap_or("默认"),
                                failure.user_message,
                                next_model
                            ),
                            Some(api_key),
                        );
                        last_err = Some(failure);
                        continue;
                    }
                    return Some(Err(failure));
                }
            }
        }
        last_err.map(Err)
    }

    async fn preload_cli_artifact_with_retries(
        &self,
        id: ComponentId,
        enabled: bool,
        bin_dir: &PathBuf,
        home: &std::path::Path,
        api_key: &str,
        doctor_model: Option<&str>,
        max_attempts: u32,
    ) -> PreloadedCli {
        if !enabled {
            return PreloadedCli::Skipped;
        }
        let Some(meta) = self.bundle.manifest.components.get(&id) else {
            let err = format!("清单缺少 {}", id.as_str());
            self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败");
            return PreloadedCli::Failed;
        };

        // 零流量复用：受管目录中已存在完全同 SHA-256 的主程序与全部伴随运行库，且主程序可正常启动时直接跳过下载与重装
        let existing_bin = bin_dir.join(cli::binary_filename(id));
        if existing_bin.is_file() {
            let companions_ready = meta.companions.iter().all(|c| {
                let path = bin_dir.join(&c.filename);
                path.is_file()
                    && sha256_file(&path)
                        .map(|actual| actual.eq_ignore_ascii_case(&c.sha256))
                        .unwrap_or(false)
            });
            if companions_ready {
                if let Ok(actual) = sha256_file(&existing_bin) {
                    if actual.eq_ignore_ascii_case(&meta.sha256)
                        && verify::verify_cli_version(id, &existing_bin).await.is_ok()
                    {
                        self.record_path(id, existing_bin.clone());
                        self.update_row(id, StepStatus::Installing, "本机已是最新版本");
                        return PreloadedCli::AlreadyInstalled(existing_bin);
                    }
                }
            }
        }

        let mut last_err = String::new();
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

        // 确定性下载耗尽后，如有 Codex AI 自愈能力，交由 AI 多轮排查本地缓存目录/代理/网络锁占并复验下载
        if let Some(doc_model) = doctor_model {
            let fault = self.build_fault_context(
                id,
                "download",
                format!("排查并修复阻碍下载 {}（含伴随运行库）的本机缓存权限、残留锁或网络代理异常", id.title()),
                vec![format!("{} 制品及伴随运行库成功通过 SHA-256 校验落盘到本地缓存", id.title())],
                last_err.clone(),
                None,
                Some(meta.sha256.clone()),
                bin_dir,
                home,
            );
            let healed = doctor::repair_with_codex_loop(
                &self.bundle,
                fault,
                api_key,
                doc_model,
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

        // 若是 Codex 本身下载失败但本机受管目录已有可用版本，兜底复用已有 Codex 避免整个安装失去自愈引擎
        if id == ComponentId::Codex
            && existing_bin.is_file()
            && verify::verify_cli_version(id, &existing_bin).await.is_ok()
        {
            self.log.record(
                format!(
                    "[Codex 兜底] 最新版本下载受阻 ({last_err})，已复用本机现有可用 Codex CLI: {}",
                    existing_bin.display()
                ),
                Some(api_key),
            );
            self.record_path(id, existing_bin.clone());
            self.update_row(id, StepStatus::Installing, "复用本机已有版本");
            return PreloadedCli::AlreadyInstalled(existing_bin);
        }

        self.record_component_failure(id, "download", &last_err, doctor_model, api_key, "下载失败");
        PreloadedCli::Failed
    }

    async fn preload_desktop_artifact(
        &self,
        id: ComponentId,
        enabled: bool,
        bin_dir: &std::path::Path,
        home: &std::path::Path,
        api_key: &str,
        doctor_model: Option<&str>,
    ) -> PreloadedDesktop {
        if !enabled {
            return PreloadedDesktop::Skipped;
        }
        let Some(bundled_meta) = self.bundle.manifest.components.get(&id) else {
            let err = format!("清单缺少 {}", id.as_str());
            self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败");
            return PreloadedDesktop::Failed;
        };

        // 版本策略：
        // - CC Switch 使用经验证的稳定版基线（minimum_version）；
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

        self.update_row(id, StepStatus::Downloading, "准备下载...");
        let download_attempt = self
            .bundle
            .ensure_artifact_with_meta(id, &effective_meta, self.make_progress_cb(id))
            .await;

        // 若 Orca 远端最新版下载受阻但安装包有内置版本，平滑回退到内置版本兜底
        let download_attempt = match download_attempt {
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
                if let Some(doc_model) = doctor_model {
                    let fault = self.build_fault_context(
                        id,
                        "download",
                        format!("排查并修复阻碍下载 {} 安装包的本机缓存权限、锁占或代理环境异常", id.title()),
                        vec![format!("{} 安装包成功通过 SHA-256 校验并缓存至本地", id.title())],
                        err.clone(),
                        None,
                        Some(effective_meta.sha256.clone()),
                        bin_dir,
                        home,
                    );
                    let meta_for_retry = effective_meta.clone();
                    if let Ok(src) = doctor::repair_with_codex_loop(
                        &self.bundle,
                        fault,
                        api_key,
                        doc_model,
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
                self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败");
                PreloadedDesktop::Failed
            }
        }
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
        self.log.record_task_summary(
            DoctorTaskRecord {
                component: id.as_str().to_owned(),
                stage: stage.to_owned(),
                deterministic_error: err.to_owned(),
                doctor_triggered: false,
                doctor_model: doctor_model.map(str::to_owned),
                outcome: "failed".into(),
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
        doctor_model: Option<&str>,
    ) -> Option<PathBuf> {
        match preloaded {
            PreloadedCli::Skipped | PreloadedCli::Failed => None,
            PreloadedCli::AlreadyInstalled(path) => Some(path),
            PreloadedCli::Downloaded(src) => {
                match self
                    .install_or_heal_cli_from_src(id, src, bin_dir, home, api_key, doctor_model)
                    .await
                {
                    Ok(path) => Some(path),
                    Err(err) => {
                        self.record_component_failure(
                            id,
                            "install_cli",
                            &err,
                            doctor_model,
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
        doctor_model: Option<&str>,
    ) -> Option<PathBuf> {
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
                        doctor_model,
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
                            doctor_model,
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
        doctor_model: Option<&str>,
    ) -> Result<PathBuf, String> {
        let meta = self
            .bundle
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("清单缺少 {}", id.as_str()))?;
        self.update_row(id, StepStatus::Installing, "正在安装...");

        let companion_names: Vec<String> = meta
            .companions
            .iter()
            .map(|c| c.filename.clone())
            .collect();
        let first_try = async {
            let installed = cli::install_cli_binary_with_companions(
                id,
                &src,
                &companion_names,
                bin_dir,
                &meta.version,
            )?;
            verify::verify_cli_version(id, &installed.binary_path).await?;
            Ok::<PathBuf, String>(installed.binary_path)
        }
        .await;

        match first_try {
            Ok(path) => {
                self.record_path(id, path.clone());
                self.update_row(id, StepStatus::Installing, "安装完成，等待检查...");
                Ok(path)
            }
            Err(err) => {
                let Some(doc_model) = doctor_model else {
                    self.update_row(id, StepStatus::Failed, "安装失败");
                    return Err(format!(
                        "{} 确定性安装失败 ({err})，且当前账号未授权自愈模型",
                        id.title()
                    ));
                };
                let expected_bin = bin_dir.join(cli::binary_filename(id));
                let mut criteria = vec![
                    format!("文件 {} 存在且具备可执行权限", expected_bin.display()),
                    format!("{} --version 可正常启动并返回退出码 0", expected_bin.display()),
                ];
                if !companion_names.is_empty() {
                    criteria.push(format!(
                        "同目录伴随运行库全部就绪: {}",
                        companion_names.join(", ")
                    ));
                }
                let fault = self.build_fault_context(
                    id,
                    "install_cli",
                    format!(
                        "解除阻碍 {} 落盘或启动的环境问题，将已校验本地制品部署到 {} 并通过版本校验",
                        id.title(),
                        bin_dir.display()
                    ),
                    criteria,
                    err.clone(),
                    Some(src.clone()),
                    Some(meta.sha256.clone()),
                    bin_dir,
                    home,
                );
                let src_c = src.clone();
                let bd_c = bin_dir.clone();
                let comp_names_c = companion_names.clone();
                let ver_c = meta.version.clone();
                let expected_bin_c = expected_bin.clone();
                let healed_bin = doctor::repair_with_codex_loop(
                    &self.bundle,
                    fault,
                    api_key,
                    doc_model,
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
                        let bd_i = bd_c.clone();
                        let cn_i = comp_names_c.clone();
                        let ver_i = ver_c.clone();
                        let exp_i = expected_bin_c.clone();
                        async move {
                            // 若 AI 已自行落盘且全部伴随文件齐全、版本可运行则直接通过；否则再试一次确定性落盘
                            let all_companions =
                                cn_i.iter().all(|name| bd_i.join(name).is_file());
                            if exp_i.is_file()
                                && all_companions
                                && verify::verify_cli_version(id, &exp_i).await.is_ok()
                            {
                                return Ok(exp_i);
                            }
                            let installed = cli::install_cli_binary_with_companions(
                                id, &src_i, &cn_i, &bd_i, &ver_i,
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
        doctor_model: Option<&str>,
    ) -> Result<PathBuf, String> {
        // 升级旧版 Orca 前温和退出运行中的旧进程，防止 Windows NSIS / macOS DMG 覆写被锁
        if id == ComponentId::Orca && upgrading && desktop::is_desktop_process_running(id) {
            self.log.record(
                format!("检测到旧版 {} 正在运行，温和退出后升级至 v{}", id.title(), meta.version),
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
                let Some(doc_model) = doctor_model else {
                    self.update_row(id, StepStatus::Failed, "安装失败");
                    return Err(format!(
                        "{} 静默安装失败 ({err})，且当前账号未授权自愈模型",
                        id.title()
                    ));
                };
                let stage = if upgrading {
                    "upgrade_desktop"
                } else {
                    "install_desktop"
                };
                let fault = self.build_fault_context(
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
                );
                let min_ver = meta.minimum_version.clone();
                let ver_fallback = meta.version.clone();
                let verified = doctor::repair_with_codex_loop(
                    &self.bundle,
                    fault,
                    api_key,
                    doc_model,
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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
        // Agy 未被当前 Key 授权，必须自动标记为 Skipped
        assert_eq!(guard.rows[&ComponentId::Agy].status, StepStatus::Skipped);
        assert_eq!(guard.rows[&ComponentId::Agy].selected_model, None);
        drop(guard);

        // 取消勾选 Orca 后应立即标记为 Skipped，避免下载 216 MB 桌面端
        let snap = coord.set_install_orca(false).unwrap();
        assert!(!snap.install_orca);
        // 界面与流水线展示顺序：3 个 CLI -> CC Switch -> Orca（最后安装）
        let row_order: Vec<ComponentId> = snap.rows.iter().map(|r| r.id).collect();
        assert_eq!(
            row_order,
            vec![
                ComponentId::Codex,
                ComponentId::Claude,
                ComponentId::Agy,
                ComponentId::Ccswitch,
                ComponentId::Orca,
            ]
        );
        let orca_row = snap.rows.iter().find(|r| r.id == ComponentId::Orca).unwrap();
        assert_eq!(orca_row.status, StepStatus::Skipped);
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
                doctor_model: Some("gpt-5.2-codex".into()),
                outcome: "probe_failed".into(),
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
}

