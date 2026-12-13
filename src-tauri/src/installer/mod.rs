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
use desktop::DesktopInspection;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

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
            let is_thin = bundle.is_thin();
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
                    detail: if id.is_cli() {
                        "等待连接密钥后规划授权模型与激活状态".into()
                    } else if is_thin {
                        "自动检测本机版本；缺失或需升级时按需高速下载并静默部署".into()
                    } else {
                        "官方离线安装包，自动检测版本并按需静默部署/升级".into()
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
        let rows_vec: Vec<ComponentRow> = guard.rows.values().cloned().collect();
        let has_failure = rows_vec.iter().any(|r| r.status == StepStatus::Failed)
            || self
                .log
                .last_task()
                .is_some_and(|t| t.outcome != "healed");
        let log_file_path = self
            .log
            .log_file_path()
            .map(|p| Diagnostics::redact(&p.display().to_string(), None));
        SetupSnapshot {
            connected: masked_key.is_some(),
            masked_key,
            plan_ready,
            authorized_agent_count,
            target: self.bundle.manifest.target.clone(),
            bundle_mode: self.bundle.manifest.mode,
            install_orca: guard.install_orca,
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
                    row.detail = "已取消勾选，跳过下载与安装（节省约 216 MB）".into();
                } else {
                    row.status = StepStatus::Pending;
                    row.progress_percent = None;
                    row.detail = if self.bundle.is_thin() {
                        "自动检测本机版本；缺失或需升级时按需高速下载并静默部署".into()
                    } else {
                        "官方离线安装包，自动检测版本并按需静默部署/升级".into()
                    };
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
        let mut desktop_hints: BTreeMap<ComponentId, (Option<String>, String)> = BTreeMap::new();
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            if let Some(meta) = self.bundle.manifest.components.get(&id) {
                let hint = match desktop::inspect_installed_desktop(id, &meta.minimum_version) {
                    DesktopInspection::Satisfied(app) => {
                        let ver = app.raw_version.unwrap_or_else(|| meta.version.clone());
                        (
                            Some(ver.clone()),
                            format!("已检测到本机兼容版本 (v{ver})，安装时将直接复用"),
                        )
                    }
                    DesktopInspection::NeedsUpgrade { minimum, reason, .. } => (
                        Some(meta.version.clone()),
                        format!("{reason}，将用离线包覆盖升级至 v{} (>= v{minimum})", meta.version),
                    ),
                    DesktopInspection::Missing => (
                        Some(meta.version.clone()),
                        format!("官方离线安装包 (最低要求 v{})，静默部署", meta.minimum_version),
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
                    row.detail = "已取消勾选，跳过下载与安装（节省约 216 MB）".into();
                    continue;
                }
                row.status = StepStatus::Pending;
                if let Some((ver, detail)) = desktop_hints.remove(&id) {
                    row.version = ver;
                    row.detail = detail;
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
                    row.selected_model = Some(model.clone());
                    row.detail = format!(
                        "已授权（{} 个可用模型）· 首选模型 {}",
                        agent_plan.candidate_count, model
                    );
                } else {
                    row.status = StepStatus::Skipped;
                    row.selected_model = None;
                    row.detail = "当前密钥未授权该平台模型，自动跳过".into();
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
                    "decompressing" => format!("正在流式解压并校验 SHA-256（{}）...", p.source_label),
                    "verifying" => format!("正在校验 SHA-256（{}）...", p.source_label),
                    _ => {
                        let done_mb = p.downloaded_bytes as f64 / (1024.0 * 1024.0);
                        let speed_mb = p.speed_bps as f64 / (1024.0 * 1024.0);
                        if p.total_bytes > 0 {
                            let total_mb = p.total_bytes as f64 / (1024.0 * 1024.0);
                            format!(
                                "正在从{}下载 {done_mb:.1} / {total_mb:.1} MB · {speed_mb:.1} MB/s",
                                p.source_label
                            )
                        } else {
                            format!("正在从{}下载 {done_mb:.1} MB · {speed_mb:.1} MB/s", p.source_label)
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
        self.state.lock().unwrap().installed_paths.insert(id, path);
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
                    },
                    claude: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("claude-sonnet-4-5".into()),
                        candidate_count: 1,
                    },
                    agy: AgentModelPlan {
                        authorized: true,
                        preferred_model: Some("gemini-2.5-pro".into()),
                        candidate_count: 1,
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

        // 开发占位包模式：按实际授权规划核验清单 SHA-256 流水线，未授权 Agent 与取消勾选的 Orca 保持 Skipped。
        if self.bundle.manifest.stub {
            let install_orca = self.state.lock().unwrap().install_orca;
            self.log.record(
                "当前为开发占位包 (--stub)，按模型授权规划执行清单校验",
                Some(api_key),
            );
            for id in ComponentId::ALL {
                if id == ComponentId::Orca && !install_orca {
                    self.update_row(id, StepStatus::Skipped, "已取消勾选，跳过下载与安装（节省约 216 MB）");
                    continue;
                }
                if id.is_cli() && !plan.is_agent_authorized(id) {
                    self.update_row(id, StepStatus::Skipped, "当前密钥未授权该平台模型，自动跳过");
                    continue;
                }
                self.update_row(id, StepStatus::Installing, "校验内置清单摘要...");
                if !self.bundle.is_thin() {
                    self.bundle.verify_artifact(id)?;
                }
                let detail = match plan.plan_for(id).and_then(|p| p.preferred_model.as_deref()) {
                    Some(model) => format!("开发占位校验通过 · 首选模型 {model}"),
                    None => "开发占位校验通过".into(),
                };
                self.update_row(id, StepStatus::Ready, detail);
            }
            return Ok(());
        }

        let doctor_model = plan.doctor_model.as_deref();

        // 阶段 1：仅针对当前 Key 已授权的原生 CLI 并行校验并原子落盘（未授权 Agent 自动跳过）
        for id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
            if plan.is_agent_authorized(id) {
                self.update_row(id, StepStatus::Installing, "校验离线 SHA-256 并写入受管目录...");
            } else {
                self.update_row(id, StepStatus::Skipped, "当前密钥未授权该平台模型，自动跳过");
            }
        }

        let codex_fut = async {
            if plan.is_agent_authorized(ComponentId::Codex) {
                self.install_or_heal_cli(ComponentId::Codex, &bin_dir, api_key, doctor_model)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        };
        let claude_fut = async {
            if plan.is_agent_authorized(ComponentId::Claude) {
                self.install_or_heal_cli(ComponentId::Claude, &bin_dir, api_key, doctor_model)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        };
        let agy_fut = async {
            if plan.is_agent_authorized(ComponentId::Agy) {
                self.install_or_heal_cli(ComponentId::Agy, &bin_dir, api_key, doctor_model)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        };

        let (codex_res, claude_res, agy_res) = tokio::join!(codex_fut, claude_fut, agy_fut);
        let codex_bin = codex_res?;
        let claude_bin = claude_res?;
        let agy_bin = agy_res?;

        // 阶段 2：注入用户持久 PATH（Windows REG_EXPAND_SZ + WM_SETTINGCHANGE / Unix Shell Profiles）
        env::ensure_user_path(&bin_dir)?;
        self.log
            .record("已完成用户 PATH 持久化注入与环境广播", Some(api_key));

        // 阶段 3：检测已有版本并按需静默部署/覆盖升级桌面工作台（CC Switch 必装；Orca 支持按需取消勾选省流量）
        let install_orca = self.state.lock().unwrap().install_orca;
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            if id == ComponentId::Orca && !install_orca {
                self.update_row(
                    id,
                    StepStatus::Skipped,
                    "已取消勾选，跳过下载与安装（节省约 216 MB）",
                );
                self.log
                    .record("已按用户选择跳过 Orca 桌面工作台下载与安装", Some(api_key));
                continue;
            }
            self.install_or_heal_desktop(id, &bin_dir, api_key, doctor_model)
                .await?;
        }

        // 阶段 4：CC Switch 零弹窗静默配置落盘（仅写入已授权 Agent 的供应商卡片与 Live 配置）
        let selection = plan.to_agent_selection();
        let ccswitch_running_now = desktop::is_desktop_process_running(ComponentId::Ccswitch);
        let seed_summary = ccswitch::seed_silent_configuration_with_state(
            &home,
            api_key,
            &selection,
            ccswitch_running_now,
        )?;
        if seed_summary.cleaned_orphan_proxy {
            self.log.record(
                "[CC Switch 自愈] 已隔离备份并清理残留的本地代理占位符 (PROXY_MANAGED)，恢复直连配置",
                Some(api_key),
            );
        }
        if seed_summary.ccswitch_was_running {
            self.log.record(
                "已完成静默配置落盘（检测到 CC Switch 正在运行，重新打开其主窗口即可刷新供应商列表）",
                Some(api_key),
            );
        } else {
            self.log.record(
                "已完成 CC Switch 供应商与已授权 Agent 配置静默落盘（无需手动点击导入确认）",
                Some(api_key),
            );
        }

        // 阶段 5：仅对已授权 Agent 执行并发模型连接探针
        for id in plan.authorized_agents() {
            let model_hint = plan
                .plan_for(id)
                .and_then(|p| p.preferred_model.as_deref())
                .unwrap_or("默认模型");
            self.update_row(
                id,
                StepStatus::Verifying,
                format!("正在并发验证模型 ({model_hint}) 实时连通性..."),
            );
        }

        let probe_codex = async {
            match &codex_bin {
                Some(bin) => Some(
                    verify::probe_agent_connection(
                        ComponentId::Codex,
                        bin,
                        Some(api_key),
                        plan.codex.preferred_model.as_deref(),
                        &home,
                    )
                    .await,
                ),
                None => None,
            }
        };
        let probe_claude = async {
            match &claude_bin {
                Some(bin) => Some(
                    verify::probe_agent_connection(
                        ComponentId::Claude,
                        bin,
                        Some(api_key),
                        plan.claude.preferred_model.as_deref(),
                        &home,
                    )
                    .await,
                ),
                None => None,
            }
        };
        let probe_agy = async {
            match &agy_bin {
                Some(bin) => Some(
                    verify::probe_agent_connection(
                        ComponentId::Agy,
                        bin,
                        Some(api_key),
                        plan.agy.preferred_model.as_deref(),
                        &home,
                    )
                    .await,
                ),
                None => None,
            }
        };

        let (p_codex, p_claude, p_agy) = tokio::join!(probe_codex, probe_claude, probe_agy);

        for (id, maybe_res) in [
            (ComponentId::Codex, p_codex),
            (ComponentId::Claude, p_claude),
            (ComponentId::Agy, p_agy),
        ] {
            let Some(res) = maybe_res else {
                continue;
            };
            let model_label = plan
                .plan_for(id)
                .and_then(|p| p.preferred_model.as_deref())
                .unwrap_or("已授权模型");
            match res {
                Ok(outcome) => {
                    self.log.write_stage(
                        "INFO",
                        "verify.probe",
                        format!(
                            "component={} model={} outcome=ok elapsedMs={} stdoutB={} stderrB={}",
                            id.as_str(),
                            model_label,
                            outcome.elapsed_ms,
                            outcome.stdout_bytes,
                            outcome.stderr_bytes
                        ),
                        Some(api_key),
                    );
                    self.update_row(
                        id,
                        StepStatus::Ready,
                        format!("离线部署与实时模型探针验证通过（{model_label}）"),
                    );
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
                        format!("模型验证未通过: {}", failure.user_message),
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


        Ok(())
    }

    async fn install_or_heal_cli(
        &self,
        id: ComponentId,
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

        // 零流量复用：受管目录中已存在完全同 SHA-256 且可正常运行的二进制时直接跳过下载与重装
        let existing_bin = bin_dir.join(cli::binary_filename(id));
        if existing_bin.is_file() {
            if let Ok(actual) = sha256_file(&existing_bin) {
                if actual.eq_ignore_ascii_case(&meta.sha256)
                    && verify::verify_cli_version(id, &existing_bin).await.is_ok()
                {
                    self.record_path(id, existing_bin.clone());
                    self.update_row(id, StepStatus::Installing, "已命中本机最新受管二进制，零下载复用");
                    return Ok(existing_bin);
                }
            }
        }

        let src = self
            .bundle
            .ensure_artifact(id, self.make_progress_cb(id))
            .await
            .map_err(|err| {
                self.update_row(id, StepStatus::Failed, format!("下载/校验失败: {err}"));
                err
            })?;
        self.update_row(id, StepStatus::Installing, "校验通过，正在写入受管目录...");

        let first_try = async {
            let installed = cli::install_cli_binary(id, &src, bin_dir, &meta.version)?;
            verify::verify_cli_version(id, &installed.binary_path).await?;
            Ok::<PathBuf, String>(installed.binary_path)
        }
        .await;

        match first_try {
            Ok(path) => {
                self.record_path(id, path.clone());
                self.update_row(id, StepStatus::Installing, "二进制落盘与版本核验通过");
                Ok(path)
            }
            Err(err) => {
                let Some(doc_model) = doctor_model else {
                    self.update_row(id, StepStatus::Failed, format!("安装失败: {err}"));
                    return Err(format!(
                        "{} 确定性安装失败 ({err})，且当前密钥未授权 GPT/Codex 模型无法启动自动排障",
                        id.title()
                    ));
                };
                self.update_row(id, StepStatus::Healing, "触发环境异常，内置 Codex CLI 正在自愈...");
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
                        self.update_row(id, StepStatus::Failed, format!("安装失败: {err}"));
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
                        self.update_row(id, StepStatus::Failed, format!("复验未通过: {ve}"));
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

    async fn install_or_heal_desktop(
        &self,
        id: ComponentId,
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
                    format!("检测到兼容现有版本 (v{ver_label})，已直接复用"),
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
                return Ok(existing.executable);
            }
            DesktopInspection::NeedsUpgrade {
                app,
                minimum,
                reason,
            } => {
                self.log.record(
                    format!(
                        "[版本升级] {} ({}) 不满足最低要求 v{minimum} ({reason})，开始离线覆盖升级至 v{}",
                        id.title(),
                        app.executable.display(),
                        meta.version
                    ),
                    Some(api_key),
                );
                self.update_row(
                    id,
                    StepStatus::Installing,
                    format!("{reason}，正在执行本地离线包覆盖升级..."),
                );
                true
            }
            DesktopInspection::Missing => {
                self.update_row(id, StepStatus::Installing, "正在执行本地离线包静默部署...");
                false
            }
        };

        let src = self
            .bundle
            .ensure_artifact(id, self.make_progress_cb(id))
            .await
            .map_err(|err| {
                self.update_row(id, StepStatus::Failed, format!("下载/校验失败: {err}"));
                err
            })?;
        self.update_row(
            id,
            StepStatus::Installing,
            if upgrading {
                "校验通过，正在静默覆盖升级..."
            } else {
                "校验通过，正在静默部署..."
            },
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
                    Some(ver.clone()),
                    if upgrading {
                        format!("离线覆盖升级完成 (v{ver})")
                    } else {
                        format!("离线静默安装完成 (v{ver})")
                    },
                );
                Ok(installed.executable)
            }
            Err(err) => {
                let Some(doc_model) = doctor_model else {
                    self.update_row(id, StepStatus::Failed, format!("安装未完成: {err}"));
                    return Err(format!(
                        "{} 静默安装失败 ({err})，且当前密钥未授权 GPT/Codex 模型无法启动自动排障",
                        id.title()
                    ));
                };
                self.update_row(id, StepStatus::Healing, "静默安装受阻，内置 Codex CLI 正在自愈...");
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
                        self.update_row(id, StepStatus::Failed, format!("安装未完成: {err}"));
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
                            Some(ver.clone()),
                            format!("经 Codex 自愈并复验版本达标 (v{ver})"),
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
                            format!("自愈后版本仍未达标: {reason}"),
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
                        self.update_row(id, StepStatus::Failed, "自愈后仍未检测到有效应用入口");
                        Err(format!("{} 自愈退出后未通过独立入口核验", id.title()))
                    }
                }
            }
        }
    }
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
        let orca_row = snap.rows.iter().find(|r| r.id == ComponentId::Orca).unwrap();
        assert_eq!(orca_row.status, StepStatus::Skipped);
    }
}
