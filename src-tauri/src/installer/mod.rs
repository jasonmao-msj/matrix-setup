pub mod ccswitch;
pub mod cli;
pub mod desktop;
pub mod env;
pub mod preflight;
pub mod verify;

use crate::bundle::downloader::DownloadProgress;
use crate::bundle::{sha256_file, BundleMode, ComponentId, OfflineBundle};
use crate::credential;
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::doctor::{self, FaultContext};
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
    Downloaded { src: PathBuf, upgrading: bool },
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

    /// 校验用户输入的 API Key，向网关查询授权模型列表并生成激活规划，通过后再安全存入系统凭据库。
    pub async fn connect_and_plan_key(&self, raw_key: &str) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请待完成后再更换 API Key".to_string())?;

        let validated = credential::validate_api_key(raw_key)?;
        let plan = models::verify_key_and_plan(&validated, &self.log).await?;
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
            .map_err(|_| "安装流程正在执行中，请待完成后再移除密钥".to_string())?;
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
                let hint = match desktop::inspect_installed_desktop(id, &meta.minimum_version) {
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
            .ok_or_else(|| "请先输入并连接有效的 Token Matrix API Key".to_string())?;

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
        }
        result?;
        Ok(self.snapshot())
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
        preflight::prepare_managed_bin_dir(&bin_dir)?;
        let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;

        // 前置联动预检：检查 CC Switch 运行态、版本升级冲突与 PROXY_MANAGED 本地代理占位符
        let ccswitch_running = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        if let Some(cc_meta) = self.bundle.manifest.components.get(&ComponentId::Ccswitch) {
            if !self.bundle.manifest.stub
                && ccswitch_running
                && matches!(
                    desktop::inspect_installed_desktop(ComponentId::Ccswitch, &cc_meta.minimum_version),
                    DesktopInspection::NeedsUpgrade { .. }
                )
            {
                return Err(format!(
                    "检测到本机已安装的旧版 CC Switch 正在后台运行，低于最低要求 v{}。\
                     请先退出 CC Switch（含系统托盘图标）后重新点击安装以完成覆盖升级",
                    cc_meta.minimum_version
                ));
            }
        }
        let proxy_state = ccswitch::ensure_ccswitch_safe_for_sync(&home, ccswitch_running)?;
        if !ccswitch_running && proxy_state.is_active_or_residual() {
            self.log.record(
                format!(
                    "[CC Switch 预检] 检测到上次未清理的本地代理占位符 (PROXY_MANAGED: {}) 且 CC Switch 未运行，将在配置阶段自动隔离修复",
                    proxy_state.affected_clients().join(", ")
                ),
                Some(api_key),
            );
        }

        let plan = self.ensure_active_plan(api_key).await?;
        self.log.record(
            format!("环境预检通过，受管工具目录: {}", bin_dir.display()),
            Some(api_key),
        );

        // 开发占位包模式：按新流水线顺序核验清单 SHA-256，未授权 Agent 与取消勾选的 Orca 保持 Skipped。
        if self.bundle.manifest.stub {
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

        let doctor_model = plan.doctor_model.as_deref();
        let install_orca = self.state.lock().unwrap().install_orca;

        // 阶段 0：全量并行预下载（3 个已授权 CLI + CC Switch + 若勾选则含 Orca），单组件下载异常不阻塞其他组件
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

        let (pre_codex, pre_claude, pre_agy, pre_ccswitch, pre_orca) = tokio::join!(
            self.preload_cli_artifact(
                ComponentId::Codex,
                plan.is_agent_authorized(ComponentId::Codex),
                &bin_dir,
                api_key,
                doctor_model,
            ),
            self.preload_cli_artifact(
                ComponentId::Claude,
                plan.is_agent_authorized(ComponentId::Claude),
                &bin_dir,
                api_key,
                doctor_model,
            ),
            self.preload_cli_artifact(
                ComponentId::Agy,
                plan.is_agent_authorized(ComponentId::Agy),
                &bin_dir,
                api_key,
                doctor_model,
            ),
            self.preload_desktop_artifact(ComponentId::Ccswitch, true, api_key, doctor_model),
            self.preload_desktop_artifact(ComponentId::Orca, install_orca, api_key, doctor_model),
        );

        // 阶段 1：优先安装 3 个已授权 CLI（各自独立容错，单个异常仅提示失败、可反馈，不阻塞其余组件与后续流程）
        let (codex_bin, claude_bin, agy_bin) = tokio::join!(
            self.install_preloaded_cli(ComponentId::Codex, pre_codex, &bin_dir, api_key, doctor_model),
            self.install_preloaded_cli(ComponentId::Claude, pre_claude, &bin_dir, api_key, doctor_model),
            self.install_preloaded_cli(ComponentId::Agy, pre_agy, &bin_dir, api_key, doctor_model),
        );

        if codex_bin.is_some() || claude_bin.is_some() || agy_bin.is_some() {
            if let Err(err) = env::ensure_user_path(&bin_dir) {
                self.log.record(
                    format!("[PATH 提示] 写入用户 PATH 未完成（可手动将 {} 加入 PATH）: {err}", bin_dir.display()),
                    Some(api_key),
                );
            } else {
                self.log
                    .record("已完成用户 PATH 持久化注入与环境广播", Some(api_key));
            }
        }

        // 阶段 2：安装并配置 CC Switch（即使 CC Switch 桌面程序本身安装异常，也照常落盘 CLI 配置，保证 CLI 立即可用）
        let _ = self
            .install_preloaded_desktop(
                ComponentId::Ccswitch,
                pre_ccswitch,
                &bin_dir,
                api_key,
                doctor_model,
            )
            .await;

        let mut selection = plan.to_agent_selection();
        let ccswitch_running_now = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        let config_seeded = match ccswitch::seed_silent_configuration_with_state(
            &home,
            api_key,
            &selection,
            ccswitch_running_now,
        ) {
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
                        doctor_triggered: false,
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
                        self.update_row(id, StepStatus::Failed, "配置写入失败，可展开日志或提交反馈");
                    }
                }
                false
            }
        };

        // 阶段 3：对安装成功的已授权 CLI 并发执行连接自检（显式 --model，遇到主模型 503/不可用自动切换备用模型复验）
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
            for (id, maybe_res) in [
                (ComponentId::Codex, p_codex),
                (ComponentId::Claude, p_claude),
                (ComponentId::Agy, p_agy),
            ] {
                let Some(res) = maybe_res else {
                    continue;
                };
                match res {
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
                                    ComponentId::Codex => selection.codex_model = Some(m.clone()),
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
                                doctor_triggered: false,
                                doctor_model: plan.doctor_model.clone(),
                                outcome: "probe_failed".into(),
                                exit_code: failure.exit_code,
                                elapsed_ms: failure.elapsed_ms,
                                summary: failure.diagnostic_detail.clone(),
                            },
                            Some(api_key),
                        );
                        self.update_row(
                            id,
                            StepStatus::Failed,
                            "安装已完成，连接检查未通过（可展开日志或提交反馈）",
                        );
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
                    api_key,
                    doctor_model,
                )
                .await;
        }

        Ok(())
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

    async fn preload_cli_artifact(
        &self,
        id: ComponentId,
        enabled: bool,
        bin_dir: &PathBuf,
        api_key: &str,
        doctor_model: Option<&str>,
    ) -> PreloadedCli {
        if !enabled {
            return PreloadedCli::Skipped;
        }
        let Some(meta) = self.bundle.manifest.components.get(&id) else {
            let err = format!("清单缺少 {}", id.as_str());
            self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败，请检查网络后重试");
            return PreloadedCli::Failed;
        };

        // 零流量复用：受管目录中已存在完全同 SHA-256 且可正常运行的二进制时直接跳过下载与重装
        let existing_bin = bin_dir.join(cli::binary_filename(id));
        if existing_bin.is_file() {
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

        self.update_row(id, StepStatus::Downloading, "准备下载...");
        match self
            .bundle
            .ensure_artifact(id, self.make_progress_cb(id))
            .await
        {
            Ok(src) => {
                self.update_row(id, StepStatus::Installing, "下载完成，等待安装...");
                PreloadedCli::Downloaded(src)
            }
            Err(err) => {
                self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败，请检查网络后重试");
                PreloadedCli::Failed
            }
        }
    }

    async fn preload_desktop_artifact(
        &self,
        id: ComponentId,
        enabled: bool,
        api_key: &str,
        doctor_model: Option<&str>,
    ) -> PreloadedDesktop {
        if !enabled {
            return PreloadedDesktop::Skipped;
        }
        let Some(meta) = self.bundle.manifest.components.get(&id) else {
            let err = format!("清单缺少 {}", id.as_str());
            self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败，请检查网络后重试");
            return PreloadedDesktop::Failed;
        };

        let upgrading = match desktop::inspect_installed_desktop(id, &meta.minimum_version) {
            DesktopInspection::Satisfied(existing) => {
                let ver_label = existing
                    .raw_version
                    .clone()
                    .unwrap_or_else(|| meta.minimum_version.clone());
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
                        "[版本升级] {} ({}) 不满足最低要求 v{minimum} ({reason})，开始准备升级至 v{}",
                        id.title(),
                        app.executable.display(),
                        meta.version
                    ),
                    Some(api_key),
                );
                true
            }
            DesktopInspection::Missing => false,
        };

        self.update_row(id, StepStatus::Downloading, "准备下载...");
        match self
            .bundle
            .ensure_artifact(id, self.make_progress_cb(id))
            .await
        {
            Ok(src) => {
                self.update_row(
                    id,
                    StepStatus::Pending,
                    if upgrading {
                        "已下载，等待更新..."
                    } else {
                        "已下载，等待安装..."
                    },
                );
                PreloadedDesktop::Downloaded { src, upgrading }
            }
            Err(err) => {
                self.record_component_failure(id, "download", &err, doctor_model, api_key, "下载失败，请检查网络后重试");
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
        api_key: &str,
        doctor_model: Option<&str>,
    ) -> Option<PathBuf> {
        match preloaded {
            PreloadedCli::Skipped | PreloadedCli::Failed => None,
            PreloadedCli::AlreadyInstalled(path) => Some(path),
            PreloadedCli::Downloaded(src) => {
                match self
                    .install_or_heal_cli_from_src(id, src, bin_dir, api_key, doctor_model)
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
                            "安装失败，可展开日志或提交反馈",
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
        api_key: &str,
        doctor_model: Option<&str>,
    ) -> Option<PathBuf> {
        match preloaded {
            PreloadedDesktop::Skipped | PreloadedDesktop::Failed => None,
            PreloadedDesktop::AlreadySatisfied(app) => Some(app.executable),
            PreloadedDesktop::Downloaded { src, upgrading } => {
                match self
                    .install_or_heal_desktop_from_src(
                        id,
                        src,
                        upgrading,
                        bin_dir,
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
                            "安装失败，可展开日志或提交反馈",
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

        let first_try = async {
            let installed = cli::install_cli_binary(id, &src, bin_dir, &meta.version)?;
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
                    self.update_row(id, StepStatus::Failed, "安装失败，可展开日志查看原因");
                    return Err(format!(
                        "{} 确定性安装失败 ({err})，且当前密钥未授权 GPT/Codex 模型无法启动自动排障",
                        id.title()
                    ));
                };
                self.update_row(id, StepStatus::Healing, "安装受阻，正在自动修复...");
                let fault = FaultContext {
                    component: id,
                    component_title: id.title(),
                    stage: "install_cli",
                    deterministic_error: err.clone(),
                    offline_artifact_path: src,
                    expected_sha256: meta.sha256.clone(),
                    target_os: std::env::consts::OS,
                    target_arch: std::env::consts::ARCH,
                    managed_bin_dir: bin_dir.clone(),
                };
                doctor::attempt_codex_repair(&self.bundle, &fault, api_key, doc_model, &self.log)
                    .await
                    .map_err(|heal_err| {
                        self.update_row(id, StepStatus::Failed, "安装失败，可展开日志查看原因");
                        format!(
                            "{} 确定性安装失败 ({err})，且 Codex 自愈未完成 ({heal_err})",
                            id.title()
                        )
                    })?;

                // 零信任回炉复验
                let expected_bin = bin_dir.join(cli::binary_filename(id));
                verify::verify_cli_version(id, &expected_bin)
                    .await
                    .map_err(|ve| {
                        self.log.record_task_summary(
                            DoctorTaskRecord {
                                component: id.as_str().to_owned(),
                                stage: "install_cli".into(),
                                deterministic_error: err.clone(),
                                doctor_triggered: true,
                                doctor_model: Some(doc_model.to_owned()),
                                outcome: "post_verify_failed".into(),
                                exit_code: Some(0),
                                elapsed_ms: 0,
                                summary: format!("自愈退出后独立版本复验未通过: {ve}"),
                            },
                            Some(api_key),
                        );
                        self.update_row(id, StepStatus::Failed, "安装检查未通过，可展开日志查看");
                        ve
                    })?;
                self.log.record_task_summary(
                    DoctorTaskRecord {
                        component: id.as_str().to_owned(),
                        stage: "install_cli".into(),
                        deterministic_error: err,
                        doctor_triggered: true,
                        doctor_model: Some(doc_model.to_owned()),
                        outcome: "healed".into(),
                        exit_code: Some(0),
                        elapsed_ms: 0,
                        summary: format!("{} 经 Codex 自愈后通过独立版本复验", id.title()),
                    },
                    Some(api_key),
                );
                self.record_path(id, expected_bin.clone());
                Ok(expected_bin)
            }
        }
    }

    async fn install_or_heal_desktop_from_src(
        &self,
        id: ComponentId,
        src: PathBuf,
        upgrading: bool,
        bin_dir: &PathBuf,
        api_key: &str,
        doctor_model: Option<&str>,
    ) -> Result<PathBuf, String> {
        let meta = self
            .bundle
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("清单缺少 {}", id.as_str()))?;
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
                    self.update_row(id, StepStatus::Failed, "安装失败，可展开日志查看原因");
                    return Err(format!(
                        "{} 静默安装失败 ({err})，且当前密钥未授权 GPT/Codex 模型无法启动自动排障",
                        id.title()
                    ));
                };
                self.update_row(id, StepStatus::Healing, "安装受阻，正在自动修复...");
                let fault = FaultContext {
                    component: id,
                    component_title: id.title(),
                    stage: if upgrading {
                        "upgrade_desktop"
                    } else {
                        "install_desktop"
                    },
                    deterministic_error: err.clone(),
                    offline_artifact_path: src,
                    expected_sha256: meta.sha256.clone(),
                    target_os: std::env::consts::OS,
                    target_arch: std::env::consts::ARCH,
                    managed_bin_dir: bin_dir.clone(),
                };
                doctor::attempt_codex_repair(&self.bundle, &fault, api_key, doc_model, &self.log)
                    .await
                    .map_err(|heal_err| {
                        self.update_row(id, StepStatus::Failed, "安装失败，可展开日志查看原因");
                        format!(
                            "{} 静默安装失败 ({err})，且 Codex 自愈未完成 ({heal_err})",
                            id.title()
                        )
                    })?;

                match desktop::inspect_installed_desktop(id, &meta.minimum_version) {
                    DesktopInspection::Satisfied(verified) => {
                        let ver = verified
                            .raw_version
                            .unwrap_or_else(|| meta.version.clone());
                        self.log.record_task_summary(
                            DoctorTaskRecord {
                                component: id.as_str().to_owned(),
                                stage: if upgrading {
                                    "upgrade_desktop".into()
                                } else {
                                    "install_desktop".into()
                                },
                                deterministic_error: err,
                                doctor_triggered: true,
                                doctor_model: Some(doc_model.to_owned()),
                                outcome: "healed".into(),
                                exit_code: Some(0),
                                elapsed_ms: 0,
                                summary: format!(
                                    "{} 经 Codex 自愈并复验版本达标 (v{ver})",
                                    id.title()
                                ),
                            },
                            Some(api_key),
                        );
                        self.record_path(id, verified.executable.clone());
                        self.update_row_with_version(
                            id,
                            StepStatus::Ready,
                            Some(ver),
                            "已自动修复并安装完成",
                        );
                        Ok(verified.executable)
                    }
                    DesktopInspection::NeedsUpgrade { reason, .. } => {
                        self.log.record_task_summary(
                            DoctorTaskRecord {
                                component: id.as_str().to_owned(),
                                stage: "upgrade_desktop".into(),
                                deterministic_error: err,
                                doctor_triggered: true,
                                doctor_model: Some(doc_model.to_owned()),
                                outcome: "post_verify_failed".into(),
                                exit_code: Some(0),
                                elapsed_ms: 0,
                                summary: format!("自愈后仍低于最低版本要求: {reason}"),
                            },
                            Some(api_key),
                        );
                        self.update_row(
                            id,
                            StepStatus::Failed,
                            "版本更新未完成，可展开日志查看原因",
                        );
                        Err(format!("{} 自愈退出后未通过最低版本复验: {reason}", id.title()))
                    }
                    DesktopInspection::Missing => {
                        self.log.record_task_summary(
                            DoctorTaskRecord {
                                component: id.as_str().to_owned(),
                                stage: "install_desktop".into(),
                                deterministic_error: err,
                                doctor_triggered: true,
                                doctor_model: Some(doc_model.to_owned()),
                                outcome: "post_verify_failed".into(),
                                exit_code: Some(0),
                                elapsed_ms: 0,
                                summary: "自愈后仍未检测到有效应用入口".into(),
                            },
                            Some(api_key),
                        );
                        self.update_row(id, StepStatus::Failed, "未检测到已安装的应用，可展开日志查看");
                        Err(format!("{} 自愈退出后未通过独立入口核验", id.title()))
                    }
                }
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
}

