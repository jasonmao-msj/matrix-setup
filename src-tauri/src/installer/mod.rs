pub mod ccswitch;
pub mod cli;
pub mod desktop;
pub mod env;
pub mod preflight;
pub mod verify;

use crate::bundle::{ComponentId, OfflineBundle};
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::doctor::{self, FaultContext};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    Installing,
    Healing,
    Verifying,
    Ready,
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
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupSnapshot {
    pub connected: bool,
    pub masked_key: Option<String>,
    pub target: String,
    pub stub_bundle: bool,
    pub running: bool,
    pub started_at: u64,
    pub elapsed_ms: u64,
    pub rows: Vec<ComponentRow>,
    pub events: Vec<String>,
}

struct InnerState {
    running: bool,
    started_at: u64,
    finished_at: u64,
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
        let mut rows = BTreeMap::new();
        for id in ComponentId::ALL {
            let version = bundle.manifest.components.get(&id).map(|c| c.version.clone());
            rows.insert(
                id,
                ComponentRow {
                    id,
                    title: id.title(),
                    kind: if id.is_cli() { "cli" } else { "desktop" },
                    status: StepStatus::Pending,
                    version,
                    detail: if id.is_cli() {
                        "原生单文件 CLI，免 Node/npm 离线部署".into()
                    } else {
                        "官方离线安装包，静默部署".into()
                    },
                },
            );
        }
        Self {
            bundle,
            log: Diagnostics::default(),
            gate: tokio::sync::Mutex::new(()),
            state: Arc::new(Mutex::new(InnerState {
                running: false,
                started_at: 0,
                finished_at: 0,
                rows,
                installed_paths: BTreeMap::new(),
            })),
        }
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
        SetupSnapshot {
            connected: masked_key.is_some(),
            masked_key,
            target: self.bundle.manifest.target.clone(),
            stub_bundle: self.bundle.manifest.stub,
            running: guard.running,
            started_at: guard.started_at,
            elapsed_ms,
            rows: guard.rows.values().cloned().collect(),
            events: self.log.snapshot(),
        }
    }

    fn update_row(&self, id: ComponentId, status: StepStatus, detail: impl Into<String>) {
        let mut guard = self.state.lock().unwrap();
        if let Some(row) = guard.rows.get_mut(&id) {
            row.status = status;
            row.detail = detail.into();
        }
    }

    fn record_path(&self, id: ComponentId, path: PathBuf) {
        self.state.lock().unwrap().installed_paths.insert(id, path);
    }

    pub fn open_desktop_app(&self, id: ComponentId) -> Result<(), String> {
        let path = self
            .state
            .lock()
            .unwrap()
            .installed_paths
            .get(&id)
            .cloned()
            .or_else(|| desktop::detect_installed_desktop(id))
            .ok_or_else(|| format!("尚未在本机检测到已安装的 {}", id.title()))?;

        #[cfg(target_os = "macos")]
        {
            if let Some(app_bundle) = path
                .ancestors()
                .find(|p| p.extension().is_some_and(|ext| ext == "app"))
            {
                std::process::Command::new("/usr/bin/open")
                    .arg("-a")
                    .arg(app_bundle)
                    .spawn()
                    .map_err(|e| format!("启动 {} 失败: {e}", id.title()))?;
                return Ok(());
            }
        }

        let mut cmd = std::process::Command::new(&path);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn()
            .map_err(|e| format!("启动 {} 失败: {e}", id.title()))?;
        Ok(())
    }

    pub async fn run_full_install(&self) -> Result<SetupSnapshot, String> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| "安装流程正在执行中，请勿重复启动".to_string())?;

        let api_key = credential::load_api_key()?
            .ok_or_else(|| "请先输入并保存 Token Matrix API Key".to_string())?;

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

    async fn execute_pipeline(&self, api_key: &str) -> Result<(), String> {
        preflight::verify_host_compatibility(&self.bundle)?;
        let bin_dir = preflight::managed_bin_dir()?;
        preflight::prepare_managed_bin_dir(&bin_dir)?;
        self.log.record(
            format!("环境预检通过，受管工具目录: {}", bin_dir.display()),
            Some(api_key),
        );

        // 开发占位包模式：仅核验离线清单 SHA-256 流水线与隔离状态流转，不向宿主机写入假二进制。
        if self.bundle.manifest.stub {
            self.log.record(
                "当前为开发占位离线包 (--stub)，执行清单 SHA-256 校验与快速模拟流转",
                Some(api_key),
            );
            for id in ComponentId::ALL {
                self.update_row(id, StepStatus::Installing, "校验内置离线包摘要...");
                self.bundle.verify_artifact(id)?;
                self.update_row(id, StepStatus::Ready, "开发占位校验通过");
            }
            return Ok(());
        }

        // 阶段 1：并行校验并原子落盘三大原生 CLI（全程零网络下载，3~5 秒完成）
        for id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
            self.update_row(id, StepStatus::Installing, "校验离线 SHA-256 并写入受管目录...");
        }
        let (codex_res, claude_res, agy_res) = tokio::join!(
            self.install_or_heal_cli(ComponentId::Codex, &bin_dir, api_key),
            self.install_or_heal_cli(ComponentId::Claude, &bin_dir, api_key),
            self.install_or_heal_cli(ComponentId::Agy, &bin_dir, api_key),
        );
        let codex_bin = codex_res?;
        let claude_bin = claude_res?;
        let agy_bin = agy_res?;

        // 阶段 2：注入用户持久 PATH（Windows REG_EXPAND_SZ + WM_SETTINGCHANGE / Unix Shell Profiles）
        env::ensure_user_path(&bin_dir)?;
        self.log
            .record("已完成用户 PATH 持久化注入与环境广播", Some(api_key));

        // 阶段 3：静默安装桌面工作台（CC Switch & Orca），失败时自动移交内置 Codex CLI 自愈
        for id in [ComponentId::Ccswitch, ComponentId::Orca] {
            self.install_or_heal_desktop(id, &bin_dir, api_key).await?;
        }

        // 阶段 4：CC Switch 零弹窗静默配置落盘（SQLite 同步 + 三大客户端 Live 配置原子落盘）
        let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
        let selection = ccswitch::AgentSelection::default();
        ccswitch::seed_silent_configuration(&home, api_key, &selection)?;
        self.log.record(
            "已完成 CC Switch 供应商与三大 Agent 配置静默落盘（无需手动点击导入确认）",
            Some(api_key),
        );

        // 阶段 5：三路并发模型连接探针（耗时收敛至单次响应延迟）
        for id in [ComponentId::Codex, ComponentId::Claude, ComponentId::Agy] {
            self.update_row(id, StepStatus::Verifying, "正在并发验证 Token Matrix 模型连通性...");
        }
        let (p_codex, p_claude, p_agy) = tokio::join!(
            verify::probe_agent_connection(ComponentId::Codex, &codex_bin),
            verify::probe_agent_connection(ComponentId::Claude, &claude_bin),
            verify::probe_agent_connection(ComponentId::Agy, &agy_bin),
        );

        for (id, res) in [
            (ComponentId::Codex, p_codex),
            (ComponentId::Claude, p_claude),
            (ComponentId::Agy, p_agy),
        ] {
            match res {
                Ok(()) => self.update_row(id, StepStatus::Ready, "离线部署与实时模型探针验证通过"),
                Err(e) => {
                    self.update_row(id, StepStatus::Failed, format!("模型验证未通过: {e}"));
                    self.log
                        .record(format!("[验证提示] {}: {e}", id.title()), Some(api_key));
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
    ) -> Result<PathBuf, String> {
        let meta = self
            .bundle
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("清单缺少 {}", id.as_str()))?;
        let src = self.bundle.verify_artifact(id)?;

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
                doctor::attempt_codex_repair(&self.bundle, &fault, api_key, "gpt-5.2-codex", &self.log)
                    .await
                    .map_err(|heal_err| {
                        self.update_row(id, StepStatus::Failed, format!("安装失败: {err}"));
                        format!("{} 确定性安装失败 ({err})，且 Codex 自愈未完成 ({heal_err})", id.title())
                    })?;

                // 零信任回炉复验
                let expected_bin = bin_dir.join(cli::binary_filename(id));
                verify::verify_cli_version(id, &expected_bin).await.map_err(|ve| {
                    self.update_row(id, StepStatus::Failed, format!("复验未通过: {ve}"));
                    ve
                })?;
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
    ) -> Result<PathBuf, String> {
        if let Some(existing) = desktop::detect_installed_desktop(id) {
            self.record_path(id, existing.clone());
            self.update_row(id, StepStatus::Ready, "检测到兼容现有安装，已直接复用");
            self.log
                .record(format!("复用已安装的 {}: {}", id.title(), existing.display()), Some(api_key));
            return Ok(existing);
        }

        let meta = self
            .bundle
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("清单缺少 {}", id.as_str()))?;
        self.update_row(id, StepStatus::Installing, "正在执行本地离线包静默部署...");
        let src = self.bundle.verify_artifact(id)?;

        match desktop::install_desktop_artifact(id, &src, &meta.format).await {
            Ok(exe_path) => {
                self.record_path(id, exe_path.clone());
                self.update_row(id, StepStatus::Ready, "离线静默安装完成");
                Ok(exe_path)
            }
            Err(err) => {
                self.update_row(id, StepStatus::Healing, "静默安装受阻，内置 Codex CLI 正在自愈...");
                let fault = FaultContext {
                    component: id,
                    component_title: id.title(),
                    stage: "install_desktop",
                    deterministic_error: err.clone(),
                    offline_artifact_path: src,
                    expected_sha256: meta.sha256.clone(),
                    target_os: std::env::consts::OS,
                    target_arch: std::env::consts::ARCH,
                    managed_bin_dir: bin_dir.clone(),
                };
                doctor::attempt_codex_repair(&self.bundle, &fault, api_key, "gpt-5.2-codex", &self.log)
                    .await
                    .map_err(|heal_err| {
                        self.update_row(id, StepStatus::Failed, format!("安装未完成: {err}"));
                        format!("{} 静默安装失败 ({err})，且 Codex 自愈未完成 ({heal_err})", id.title())
                    })?;

                let verified = desktop::detect_installed_desktop(id).ok_or_else(|| {
                    self.update_row(id, StepStatus::Failed, "自愈后仍未检测到有效应用入口");
                    format!("{} 自愈退出后未通过独立入口核验", id.title())
                })?;
                self.record_path(id, verified.clone());
                self.update_row(id, StepStatus::Ready, "经 Codex 自愈并复验就绪");
                Ok(verified)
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
