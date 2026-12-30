use crate::bundle::{ComponentId, OfflineBundle};
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::installer::{ccswitch, cli, verify};
use crate::models;
use crate::repair::{
    RepairConversationTurn, RepairPendingQuestion, RepairQuestionOption, RepairStepKind,
    RepairUserNote,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

/// 单次异常最多允许 AI 自愈引擎迭代修复的失败轮次（绝不一次失败就放弃）。
pub const MAX_REPAIR_ROUNDS: u32 = 3;

/// 单次交互式修复会话最多允许 AI 向用户提问的次数，防止无限追问。
pub const MAX_USER_TURNS: u32 = 6;

/// 单次交互式修复会话最多允许用户中途触发「立即调整（不扣轮次）」的次数。
pub const MAX_REORIENTS: u32 = 5;

/// AI 自主结束/提问协议文件（位于隔离沙箱根目录）。
pub const REPAIR_OUTCOME_FILE: &str = "repair-outcome.json";

/// 前端快照中保留的最大实时动作步骤条数。
pub const MAX_REPAIR_STEPS: usize = 40;

const MAX_STREAM_LINE_BYTES: usize = 256 * 1024;
const MAX_TAIL_BUFFER_BYTES: usize = 64 * 1024;

/// 多 CLI 兜底自愈引擎固定优先级：Codex CLI -> Claude Code -> Antigravity CLI。
pub const DOCTOR_PRIORITY: [ComponentId; 3] = [
    ComponentId::Codex,
    ComponentId::Claude,
    ComponentId::Agy,
];

/// 三段式进程看门狗：活跃心跳续命 + 安全兜底上限 + 终态静默收割（Terminal-Idle Grace）。
#[derive(Debug, Clone, Copy)]
pub struct WatchdogConfig {
    /// 连续无任何 stdout/stderr 输出达到该时长即判僵死（生产默认 180 秒）。
    pub idle_stall_timeout: Duration,
    /// 防止极端死循环刷屏的绝对安全上限（生产默认 20 分钟）。
    pub hard_safety_cap: Duration,
    /// 捕获流式终态（`turn.completed` / `result`）或合法 `repair-outcome.json` 后，
    /// 若进程因孙进程占管道迟迟不退，等待的静默宽限时长（默认 8 秒）。
    pub terminal_grace_idle: Duration,
    /// 捕获终态信号后即便 stdout 持续输出残余收尾日志也强制收割的绝对封顶时长（默认 20 秒）。
    pub terminal_grace_max: Duration,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            idle_stall_timeout: Duration::from_secs(180),
            hard_safety_cap: Duration::from_secs(1200),
            terminal_grace_idle: Duration::from_secs(8),
            terminal_grace_max: Duration::from_secs(20),
        }
    }
}

impl WatchdogConfig {
    /// 自动安装期无人值守自愈专用：更紧凑的停滞与墙钟上限，防止单次异常卡死或长时间消耗额度。
    pub fn unattended() -> Self {
        Self {
            idle_stall_timeout: Duration::from_secs(120),
            hard_safety_cap: Duration::from_secs(300),
            terminal_grace_idle: Duration::from_secs(8),
            terminal_grace_max: Duration::from_secs(20),
        }
    }
}

/// 通过 `tokio::sync::watch` 传递的会话控制信号：
/// - `cancel = true` 立刻优雅终止子进程并结束会话；
/// - `reorient_gen` 单调递增，每次递增触发优雅中断当前轮次并不扣失败配额续跑。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepairControlState {
    pub cancel: bool,
    pub reorient_gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairOutcomeStatus {
    Fixed,
    NeedUser,
    Unfixable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairOutcome {
    pub status: RepairOutcomeStatus,
    pub summary: String,
    pub touched_files: Vec<String>,
    pub question: Option<String>,
    pub options: Vec<RepairQuestionOption>,
    pub allow_free_text: bool,
}

#[derive(Debug, Clone)]
pub enum DoctorEvent {
    RoundStart {
        round: u32,
        max_rounds: u32,
        engine: ComponentId,
    },
    Step {
        kind: RepairStepKind,
        text: String,
        detail: Option<String>,
    },
    TouchedFiles(Vec<String>),
    PhaseMessage(String),
    Verifying {
        round: u32,
        engine: ComponentId,
    },
    WaitingUser(RepairPendingQuestion),
}

#[derive(Debug, Clone)]
pub struct UserReplyPayload {
    pub reply_text: String,
    pub image_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserWaitAbort {
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct RepairSessionOutcome<T> {
    pub value: T,
    pub engine: ComponentId,
    pub rounds: u32,
    pub summary: String,
    pub touched_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum RepairLoopError {
    Cancelled,
    Failed {
        message: String,
        engine: Option<ComponentId>,
        rounds: u32,
        summary: String,
        touched_files: Vec<String>,
    },
}

impl RepairLoopError {
    pub fn into_message(self) -> String {
        match self {
            Self::Cancelled => "用户已停止 AI 修复".into(),
            Self::Failed { message, .. } => message,
        }
    }
}

/// 单个可用于 AI 自愈的 CLI 引擎候选（由账号模型规划生成）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCandidate {
    pub engine: ComponentId,
    pub model: String,
    pub candidate_models: Vec<String>,
}

/// 已校验可执行的 AI 自愈引擎实例。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDoctorEngine {
    pub engine: ComponentId,
    pub binary: PathBuf,
    pub model: String,
    pub candidate_models: Vec<String>,
    pub from_installed: bool,
    /// `true` 表示 `binary` 指向的是官方 `codex-package.tar.gz` 压缩包（运行前需在沙箱临时目录整包解开）。
    pub is_codex_package_archive: bool,
}

impl ResolvedDoctorEngine {
    pub fn engine_source_tag(&self) -> &'static str {
        if self.from_installed {
            "installed_standard"
        } else {
            "cached_sandbox"
        }
    }
}

/// 当前安装进度快照中的单组件状态，供 AI 完整感知整体进度。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentProgressBrief {
    pub id: String,
    pub title: String,
    pub status: String,
    pub version: Option<String>,
    pub selected_model: Option<String>,
    pub install_path: Option<String>,
    pub detail: String,
}

/// 每一轮 AI 尝试的留痕，传递给后续轮次与备用引擎，强迫 AI 基于最新确定性验证结果调整方案。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairAttemptRecord {
    pub engine: String,
    pub round: u32,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub ai_summary: String,
    pub verifier_error: String,
}

/// 触发 AI 兜底自愈层的完整故障上下文（落盘为 `fault-context.json`，全量脱敏）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultContext {
    pub component: ComponentId,
    pub component_title: &'static str,
    pub stage: &'static str,
    pub goal: String,
    pub acceptance_criteria: Vec<String>,
    pub deterministic_error: String,
    pub offline_artifact_path: Option<PathBuf>,
    pub expected_sha256: Option<String>,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub managed_bin_dir: PathBuf,
    pub home_dir: PathBuf,
    pub log_file_path: Option<PathBuf>,
    pub recent_log_file: String,
    pub install_progress: Vec<ComponentProgressBrief>,
    pub round: u32,
    pub max_rounds: u32,
    pub previous_attempts: Vec<RepairAttemptRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_markdown: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_paths: Vec<PathBuf>,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub outcome_file: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conversation: Vec<RepairConversationTurn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_notes: Vec<RepairUserNote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_steps_summary: Vec<String>,
    #[serde(skip)]
    pub probe_nonce: Option<String>,
}

fn codex_bin_filename() -> &'static str {
    if cfg!(windows) {
        "codex.exe"
    } else {
        "codex"
    }
}

fn ordered_candidates<'a>(candidates: &'a [DoctorCandidate]) -> Vec<&'a DoctorCandidate> {
    let mut ordered = Vec::new();
    for priority_id in DOCTOR_PRIORITY {
        if let Some(cand) = candidates.iter().find(|c| c.engine == priority_id) {
            ordered.push(cand);
        }
    }
    ordered
}

/// 按固定优先级（Codex CLI -> Claude Code -> Antigravity CLI）解析当前本机可用的 AI 自愈引擎列表：
/// 1. 优先从受管目录已安装的 CLI 中按顺序筛选并通过 `--version` 实测可用者（确保真能启动）；
/// 2. 若本机尚无任何可用已安装 CLI（例如早期 preflight 阶段），再按顺序尝试从本地离线包/缓存准备引擎；
/// 3. 传入 `avoid_broken_component` 时跳过当前正在修复的损坏组件自身（例如 Codex 安装失败时直接跳过 Codex，用 Claude Code / Antigravity CLI 兜底）。
pub async fn resolve_doctor_engines(
    bundle: &OfflineBundle,
    managed_bin_dir: &Path,
    candidates: &[DoctorCandidate],
    avoid_broken_component: Option<ComponentId>,
) -> Vec<ResolvedDoctorEngine> {
    let ordered = ordered_candidates(candidates);
    let mut resolved = Vec::new();

    // 第一梯队（installed_standard）：从本机已安装的标准 CLI 按 Codex -> Claude -> Antigravity 顺序探测并实测可启动
    for cand in &ordered {
        if avoid_broken_component == Some(cand.engine) {
            continue;
        }
        let Some(installed_bin) = cli::detect_managed_cli(cand.engine, managed_bin_dir) else {
            continue;
        };
        let require_codex_package = cand.engine == ComponentId::Codex
            && bundle
                .manifest
                .components
                .get(&ComponentId::Codex)
                .is_some_and(|m| m.format.eq_ignore_ascii_case("codex_package"));
        if require_codex_package
            && cli::verify_codex_binary_package_integrity(&installed_bin).is_err()
        {
            continue;
        }
        if verify::verify_cli_version(cand.engine, &installed_bin)
            .await
            .is_ok()
        {
            resolved.push(ResolvedDoctorEngine {
                engine: cand.engine,
                binary: installed_bin,
                model: cand.model.clone(),
                candidate_models: cand.candidate_models.clone(),
                from_installed: true,
                is_codex_package_archive: false,
            });
        }
    }

    if !resolved.is_empty() {
        return resolved;
    }

    // 第二梯队（cached_sandbox）：本机尚无健康标准 CLI 时，按同一优先级复用本地离线/缓存制品（含 Codex 官方整包）原地沙箱运行
    for cand in &ordered {
        if avoid_broken_component == Some(cand.engine) {
            continue;
        }
        let is_codex_pkg = cand.engine == ComponentId::Codex
            && bundle
                .manifest
                .components
                .get(&ComponentId::Codex)
                .is_some_and(|m| m.format.eq_ignore_ascii_case("codex_package"));
        if let Ok(path) = bundle.ensure_artifact(cand.engine, |_| {}).await {
            if !path.is_file() {
                continue;
            }
            if is_codex_pkg {
                resolved.push(ResolvedDoctorEngine {
                    engine: cand.engine,
                    binary: path,
                    model: cand.model.clone(),
                    candidate_models: cand.candidate_models.clone(),
                    from_installed: false,
                    is_codex_package_archive: true,
                });
                break;
            }
            if verify::verify_cli_version(cand.engine, &path).await.is_ok() {
                resolved.push(ResolvedDoctorEngine {
                    engine: cand.engine,
                    binary: path,
                    model: cand.model.clone(),
                    candidate_models: cand.candidate_models.clone(),
                    from_installed: false,
                    is_codex_package_archive: false,
                });
                break;
            }
        }
    }

    resolved
}

fn prepare_codex_sandbox(
    engine: &ResolvedDoctorEngine,
    sandbox_root: &Path,
    api_key: &str,
    probe_nonce: Option<&str>,
) -> Result<(PathBuf, PathBuf), String> {
    let codex_home = sandbox_root.join("codex-home");
    fs::create_dir_all(&codex_home).map_err(|e| format!("初始化 Codex 配置目录失败: {e}"))?;

    // 严禁单文件拷贝破坏 codex-package.json 完整性：
    // - 若来自官方 codex-package.tar.gz 缓存，则在沙箱内整包解压运行（退场自动销毁，不污染用户环境）；
    // - 若来自本机已安装的完整官方包，直接原地执行原路径并仅通过 CODEX_HOME 隔离配置。
    let doctor_bin = if engine.is_codex_package_archive {
        let pkg_dir = sandbox_root.join("codex-pkg");
        let bin_candidate = pkg_dir.join("bin").join(codex_bin_filename());
        if !bin_candidate.is_file() {
            cli::extract_tar_gz_safely(&engine.binary, &pkg_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for sub in ["bin", "codex-path", "codex-resources"] {
                    if let Ok(entries) = fs::read_dir(pkg_dir.join(sub)) {
                        for entry in entries.flatten() {
                            if entry.path().is_file() {
                                let _ = fs::set_permissions(
                                    entry.path(),
                                    fs::Permissions::from_mode(0o755),
                                );
                            }
                        }
                    }
                }
            }
            cli::validate_codex_package_dir(&pkg_dir)?;
        }
        bin_candidate
    } else {
        engine.binary.clone()
    };

    let catalog_doc =
        ccswitch::build_codex_model_catalog_json(&engine.model, &engine.candidate_models);
    fs::write(
        codex_home.join("token-matrix-model-catalog.json"),
        serde_json::to_vec_pretty(&catalog_doc).unwrap_or_default(),
    )
    .map_err(|e| format!("写入自愈沙箱 Codex 模型目录失败: {e}"))?;

    let base_url = models::effective_gateway_openai_v1();
    let config_toml = ccswitch::build_codex_config_toml_for_sandbox(
        api_key,
        &engine.model,
        &engine.candidate_models,
        &base_url,
        probe_nonce,
    )?;
    fs::write(codex_home.join("config.toml"), config_toml)
        .map_err(|e| format!("写入自愈沙箱 config.toml 失败: {e}"))?;

    Ok((doctor_bin, codex_home))
}

fn prepare_claude_sandbox(
    engine: &ResolvedDoctorEngine,
    sandbox_root: &Path,
    api_key: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let claude_home = sandbox_root.join("claude-home");
    fs::create_dir_all(&claude_home).map_err(|e| format!("初始化 Claude 排障配置目录失败: {e}"))?;

    let gateway_root = models::effective_gateway_root();
    let settings_path = claude_home.join("settings.json");
    let settings_doc = json!({
        "env": {
            "ANTHROPIC_AUTH_TOKEN": api_key,
            "ANTHROPIC_BASE_URL": gateway_root,
            "ANTHROPIC_DEFAULT_OPUS_MODEL": engine.model,
            "ANTHROPIC_DEFAULT_SONNET_MODEL": engine.model,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL": engine.model,
        }
    });
    fs::write(
        &settings_path,
        serde_json::to_vec_pretty(&settings_doc).unwrap_or_default(),
    )
    .map_err(|e| format!("写入 Claude 自愈沙箱配置失败: {e}"))?;

    Ok((claude_home, settings_path))
}

fn prepare_agy_sandbox(
    engine: &ResolvedDoctorEngine,
    sandbox_root: &Path,
    api_key: &str,
) -> Result<PathBuf, String> {
    let agy_home = sandbox_root.join("agy-home");
    let cfg_dir = agy_home.join(".gemini").join("config");
    fs::create_dir_all(&cfg_dir).map_err(|e| format!("初始化 Antigravity 排障目录失败: {e}"))?;

    let gateway_root = models::effective_gateway_root();
    let cfg_doc = json!({
        "gateway": {
            "enabled": true,
            "url": gateway_root,
            "apiKey": api_key,
            "model": engine.model,
        }
    });
    fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg_doc).unwrap_or_default(),
    )
    .map_err(|e| format!("写入 Antigravity 自愈沙箱配置失败: {e}"))?;

    Ok(agy_home)
}

fn collect_all_fault_images(fault: &FaultContext) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: &PathBuf| {
        if p.is_file() && !out.iter().any(|existing| existing == p) {
            out.push(p.clone());
        }
    };
    for img in &fault.image_paths {
        push_unique(img);
    }
    for turn in &fault.conversation {
        for img in &turn.image_paths {
            push_unique(img);
        }
    }
    for note in &fault.user_notes {
        for img in &note.image_paths {
            push_unique(img);
        }
    }
    out
}

fn build_engine_command(
    engine: &ResolvedDoctorEngine,
    sandbox_root: &Path,
    fault: &FaultContext,
    api_key: &str,
    prompt: &str,
    summary_file: &Path,
) -> Result<Command, String> {
    let all_images = collect_all_fault_images(fault);
    let mut cmd = match engine.engine {
        ComponentId::Codex => {
            let (doctor_bin, codex_home) = prepare_codex_sandbox(
                engine,
                sandbox_root,
                api_key,
                fault.probe_nonce.as_deref(),
            )?;
            let mut c = Command::new(&doctor_bin);
            for var in [
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "OPENAI_ORG_ID",
                "OPENAI_PROJECT",
                "CODEX_API_KEY",
            ] {
                c.env_remove(var);
            }
            c.env("CODEX_HOME", &codex_home)
                .args([
                    "exec",
                    "--json",
                    "--skip-git-repo-check",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "-c",
                    "cli_auth_credentials_store=\"file\"",
                    "--output-last-message",
                ])
                .arg(summary_file);
            for img in &all_images {
                c.arg("--image").arg(img);
            }
            // Codex CLI 的 `--image <FILE>...` 为多值贪婪参数，必须用 `--` 分隔位置参数 prompt，
            // 否则 prompt 会被吞入 `--image` 导致 Codex 尝试读空 stdin 秒退报错。
            c.arg("--").arg(prompt);
            c
        }
        ComponentId::Claude => {
            let (claude_home, settings_path) =
                prepare_claude_sandbox(engine, sandbox_root, api_key)?;
            let gateway_root = models::effective_gateway_root();
            let mut c = Command::new(&engine.binary);
            for (k, _) in std::env::vars() {
                let upper = k.to_ascii_uppercase();
                if upper.starts_with("ANTHROPIC_") || upper.starts_with("CLAUDE_CODE_") {
                    c.env_remove(&k);
                }
            }
            if let Some(nonce) = fault
                .probe_nonce
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                c.env(
                    "ANTHROPIC_CUSTOM_HEADERS",
                    format!("X-TM-Install-Probe: {nonce}"),
                );
            }
            c.env("CLAUDE_CONFIG_DIR", &claude_home)
                .env("ANTHROPIC_AUTH_TOKEN", api_key)
                .env("ANTHROPIC_BASE_URL", &gateway_root)
                .env("DISABLE_AUTOUPDATER", "1")
                .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
                .args([
                    "-p",
                    prompt,
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--dangerously-skip-permissions",
                    "--no-session-persistence",
                    "--strict-mcp-config",
                    "--settings",
                ])
                .arg(&settings_path)
                .args(["--model", &engine.model]);
            if fault.home_dir.is_dir() {
                c.arg("--add-dir").arg(&fault.home_dir);
            }
            if fault.managed_bin_dir.is_dir() {
                c.arg("--add-dir").arg(&fault.managed_bin_dir);
            }
            let mut added_img_dirs: Vec<PathBuf> = Vec::new();
            for img in &all_images {
                if let Some(parent) = img.parent().filter(|p| p.is_dir()) {
                    if !added_img_dirs.iter().any(|d| d == parent) {
                        c.arg("--add-dir").arg(parent);
                        added_img_dirs.push(parent.to_path_buf());
                    }
                }
            }
            c
        }
        ComponentId::Agy => {
            let agy_home = prepare_agy_sandbox(engine, sandbox_root, api_key)?;
            let mut c = Command::new(&engine.binary);
            for var in [
                "AGY_LLM_GATEWAY_API_KEY",
                "AGY_LLM_GATEWAY_URL",
                "AGY_LLM_GATEWAY_MODELS",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
            ] {
                c.env_remove(var);
            }
            // 为 Agy 设置 180s print-timeout 作为底层双保险，并协同流式终态看门狗防无限挂起
            c.env("HOME", &agy_home)
                .env("USERPROFILE", &agy_home)
                .env("GEMINI_CLI_TRUST_WORKSPACE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                .args([
                    "-p",
                    prompt,
                    "--output-format",
                    "stream-json",
                    "--dangerously-skip-permissions",
                    "--disable-slash-commands",
                    "--print-timeout",
                    "180",
                    "--model",
                    &engine.model,
                ]);
            if fault.home_dir.is_dir() {
                c.arg("--add-dir").arg(&fault.home_dir);
            }
            if fault.managed_bin_dir.is_dir() {
                c.arg("--add-dir").arg(&fault.managed_bin_dir);
            }
            let mut added_img_dirs: Vec<PathBuf> = Vec::new();
            for img in &all_images {
                if let Some(parent) = img.parent().filter(|p| p.is_dir()) {
                    if !added_img_dirs.iter().any(|d| d == parent) {
                        c.arg("--add-dir").arg(parent);
                        added_img_dirs.push(parent.to_path_buf());
                    }
                }
            }
            c
        }
        _ => {
            return Err(format!("不支持将 {} 作为 AI 自愈引擎", engine.engine.title()));
        }
    };

    cmd.current_dir(sandbox_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    Ok(cmd)
}

fn parse_agy_doctor_output(stdout: &str, stderr: &str) -> (String, bool) {
    let trimmed = stdout.trim();
    let parsed_doc: Option<Value> = serde_json::from_str::<Value>(trimmed)
        .ok()
        .filter(Value::is_object)
        .or_else(|| {
            trimmed.lines().rev().find_map(|line| {
                let candidate = line.trim();
                if !candidate.starts_with('{') || !candidate.ends_with('}') {
                    return None;
                }
                serde_json::from_str::<Value>(candidate)
                    .ok()
                    .filter(|v| {
                        v.is_object()
                            && (v.get("response").is_some()
                                || v.get("status").is_some()
                                || v.get("error").is_some())
                    })
            })
        });

    if let Some(doc) = parsed_doc {
        let err_text = match doc.get("error") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(other) => Some(other.to_string()),
        };
        if let Some(err) = err_text {
            return (err, true);
        }
        let status_bad = doc
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|st| st.eq_ignore_ascii_case("error") || st.eq_ignore_ascii_case("failed"));
        if let Some(resp) = doc.get("response").and_then(Value::as_str) {
            return (resp.trim().to_owned(), status_bad);
        }
        if status_bad {
            return (trimmed.to_owned(), true);
        }
    }

    if !trimmed.is_empty() {
        (trimmed.to_owned(), false)
    } else {
        (stderr.trim().to_owned(), false)
    }
}

fn extract_engine_summary(
    engine: ComponentId,
    summary_file: &Path,
    stdout: &str,
    stderr: &str,
    api_key: &str,
) -> (String, bool) {
    let (raw_summary, json_error) = match engine {
        ComponentId::Codex => {
            let from_file = fs::read_to_string(summary_file)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let raw = from_file.unwrap_or_else(|| {
                if !stdout.trim().is_empty() {
                    stdout.trim().to_owned()
                } else {
                    stderr.trim().to_owned()
                }
            });
            (raw, false)
        }
        ComponentId::Claude => {
            let raw = if !stdout.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                stderr.trim().to_owned()
            };
            (raw, false)
        }
        ComponentId::Agy => parse_agy_doctor_output(stdout, stderr),
        _ => (stderr.trim().to_owned(), true),
    };
    (
        Diagnostics::excerpt(&raw_summary, Some(api_key), 500),
        json_error,
    )
}

/// 宽容解析 `<sandbox>/repair-outcome.json` 三态协议文件（支持意外包裹的 Markdown 代码块并全量脱敏）。
pub fn parse_repair_outcome(raw: &str, api_key: Option<&str>) -> Option<RepairOutcome> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let cleaned = if trimmed.starts_with("```") {
        let without_open = trimmed
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(trimmed);
        without_open
            .rsplit_once("```")
            .map(|(body, _)| body.trim())
            .unwrap_or(without_open.trim())
    } else {
        trimmed
    };

    let doc: Value = serde_json::from_str::<Value>(cleaned)
        .ok()
        .filter(Value::is_object)?;

    let raw_status = doc.get("status").and_then(Value::as_str)?.trim();
    let status = match raw_status.to_ascii_lowercase().as_str() {
        "fixed" => RepairOutcomeStatus::Fixed,
        "need_user" | "need-user" | "needuser" => RepairOutcomeStatus::NeedUser,
        "unfixable" => RepairOutcomeStatus::Unfixable,
        _ => return None,
    };

    let summary = doc
        .get("summary")
        .and_then(Value::as_str)
        .map(|s| Diagnostics::redact_clip(s.trim(), api_key, 320))
        .unwrap_or_default();

    let mut touched_files: Vec<String> = Vec::new();
    let files_val = doc
        .get("touchedFiles")
        .or_else(|| doc.get("touched_files"))
        .and_then(Value::as_array);
    if let Some(arr) = files_val {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let safe = Diagnostics::redact(s, api_key);
                if !touched_files.iter().any(|existing| existing == &safe) {
                    touched_files.push(safe);
                }
            }
        }
    }

    let question = doc
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Diagnostics::redact_clip(s, api_key, 240));

    let mut options: Vec<RepairQuestionOption> = Vec::new();
    if let Some(arr) = doc.get("options").and_then(Value::as_array) {
        for item in arr {
            if options.len() >= 4 {
                break;
            }
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(label) = obj
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("opt-{}", options.len() + 1));
            let recommended = obj
                .get("recommended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let danger = obj.get("danger").and_then(Value::as_bool).unwrap_or(false);
            options.push(RepairQuestionOption {
                id,
                label: Diagnostics::redact_clip(label, api_key, 100),
                recommended,
                danger,
            });
        }
    }

    let allow_free_text = doc
        .get("allowFreeText")
        .or_else(|| doc.get("allow_free_text"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    Some(RepairOutcome {
        status,
        summary,
        touched_files,
        question,
        options,
        allow_free_text,
    })
}

fn shorten_display_path(raw: &str, home_dir: &Path) -> String {
    let trimmed = raw.trim();
    let home_str = home_dir.to_string_lossy();
    if !home_str.is_empty() && trimmed.starts_with(home_str.as_ref()) {
        let rest = &trimmed[home_str.len()..];
        if rest.is_empty() {
            return "~".into();
        }
        if rest.starts_with('/') || rest.starts_with('\\') {
            return format!("~{rest}");
        }
    }
    trimmed.to_owned()
}

fn unwrap_shell_command(raw: &str) -> &str {
    let trimmed = raw.trim();
    for prefix in [
        "/bin/zsh -lc ",
        "/bin/bash -lc ",
        "/bin/sh -lc ",
        "/bin/zsh -c ",
        "/bin/bash -c ",
        "/bin/sh -c ",
        "zsh -lc ",
        "bash -lc ",
        "sh -lc ",
        "zsh -c ",
        "bash -c ",
        "sh -c ",
        "cmd /c ",
        "cmd /C ",
        "powershell -Command ",
        "pwsh -Command ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let inner = rest.trim();
            if (inner.starts_with('\'') && inner.ends_with('\''))
                || (inner.starts_with('"') && inner.ends_with('"'))
            {
                if inner.len() >= 2 {
                    return &inner[1..inner.len() - 1];
                }
            }
            return inner;
        }
    }
    trimmed
}

/// 将 CLI 执行的 Shell 命令按保守安全原则归类为查看（Read）/ 验收（Verify）/ 改动（Write）。
pub fn classify_shell_command(raw_command: &str) -> RepairStepKind {
    let cmd = unwrap_shell_command(raw_command).trim();
    if cmd.is_empty() {
        return RepairStepKind::Read;
    }

    // 含重定向写入、命令替换副作用或高风险修改词一律归类为改动（Write），宁多提醒不漏报
    let lower = cmd.to_ascii_lowercase();
    let has_redirect = cmd.contains('>') && !cmd.contains("2>&1")
        || cmd.contains(">>")
        || cmd.contains(" > ")
        || cmd.contains("1>");
    if has_redirect {
        return RepairStepKind::Write;
    }

    for write_hint in [
        "rm ",
        "mv ",
        "cp ",
        "chmod ",
        "chown ",
        "mkdir ",
        "touch ",
        "tee ",
        "sed -i",
        "kill ",
        "pkill ",
        "killall ",
        "taskkill",
        "reg add",
        "reg delete",
        "setx ",
        "brew uninstall",
        "brew install",
        "npm uninstall",
        "npm install",
        "del ",
        "rmdir ",
        "remove-item",
        "set-content",
        "out-file",
        "move-item",
        "copy-item",
        "stop-process",
        "sqlite3 ",
    ] {
        if lower.contains(write_hint) {
            return RepairStepKind::Write;
        }
    }

    // 明确的版本/自检命令归类为 Verify
    if (lower.contains("--version") || lower.ends_with(" -v") || lower.contains(" doctor"))
        && !lower.contains("&&")
        && !lower.contains(';')
    {
        return RepairStepKind::Verify;
    }

    const READ_ONLY_BINS: &[&str] = &[
        "which",
        "where",
        "type",
        "command",
        "cat",
        "head",
        "tail",
        "ls",
        "dir",
        "env",
        "printenv",
        "grep",
        "rg",
        "find",
        "stat",
        "test",
        "[",
        "readlink",
        "realpath",
        "file",
        "wc",
        "ps",
        "pgrep",
        "id",
        "whoami",
        "uname",
        "pwd",
        "echo",
        "printf",
        "sed",
        "awk",
        "jq",
        "sort",
        "uniq",
        "cut",
        "tr",
        "get-content",
        "get-command",
        "get-childitem",
        "test-path",
        "get-process",
        "get-item",
        "where.exe",
    ];

    // 按 && / ; / || / | 拆段，仅当所有段的首命令均属于只读白名单时判为 Read
    let mut saw_segment = false;
    for seg in cmd.split(&['|', ';', '&'][..]) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        saw_segment = true;
        // 跳过形如 FOO=bar 的临时环境变量前缀
        let first_word = seg
            .split_whitespace()
            .find(|tok| !tok.contains('=') || tok.starts_with('-'))
            .unwrap_or("");
        let bin = first_word
            .rsplit(&['/', '\\'][..])
            .next()
            .unwrap_or(first_word)
            .to_ascii_lowercase();
        if bin == "reg" {
            let sub = seg.split_whitespace().nth(1).unwrap_or("").to_ascii_lowercase();
            if sub == "query" {
                continue;
            }
            return RepairStepKind::Write;
        }
        if !READ_ONLY_BINS.contains(&bin.as_str()) {
            return RepairStepKind::Write;
        }
    }

    if saw_segment {
        RepairStepKind::Read
    } else {
        RepairStepKind::Write
    }
}

#[derive(Debug, Default)]
pub struct StreamParseState {
    seen_item_ids: HashSet<String>,
    pub last_agent_message: Option<String>,
    pub json_error: bool,
    pub touched_files: Vec<String>,
}

#[derive(Debug, Default)]
pub struct ParsedLineOutput {
    pub steps: Vec<(RepairStepKind, String, Option<String>)>,
    pub new_touched_files: Vec<String>,
    /// 是否捕获到当前引擎单轮执行的流式终态事件（Codex `turn.completed`/`turn.failed`、Claude/Agy `result`）。
    pub terminal_signal: bool,
    /// 是否捕获到新一轮实际工作事件（`turn.started`/`item.started`/`tool_use`），用于防误杀取消终态宽限。
    pub active_work_event: bool,
}

fn push_unique_touched(
    state: &mut StreamParseState,
    out: &mut ParsedLineOutput,
    raw_path: &str,
    home_dir: &Path,
    api_key: Option<&str>,
) {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return;
    }
    // 忽略沙箱内部临时协议文件（如 repair-outcome.json），只向用户审计真实宿主机文件变更
    let fname = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if fname == REPAIR_OUTCOME_FILE || fname == "fault-context.json" || fname == "recent-install.log"
    {
        return;
    }
    let display = Diagnostics::redact(&shorten_display_path(trimmed, home_dir), api_key);
    if !state.touched_files.iter().any(|existing| existing == &display) {
        state.touched_files.push(display.clone());
        out.new_touched_files.push(display);
    }
}

fn classify_tool_use(
    tool_name: &str,
    input: &Value,
    home_dir: &Path,
    api_key: Option<&str>,
    state: &mut StreamParseState,
    out: &mut ParsedLineOutput,
) {
    let lower = tool_name.trim().to_ascii_lowercase();
    let path_str = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .or_else(|| input.get("target_file"))
        .or_else(|| input.get("notebook_path"))
        .and_then(Value::as_str);

    if matches!(
        lower.as_str(),
        "read" | "view" | "read_file" | "readfile" | "glob" | "grep" | "ls" | "list_directory" | "search"
    ) {
        let text = if let Some(p) = path_str {
            let short = Diagnostics::redact(&shorten_display_path(p, home_dir), api_key);
            format!("查看 {short}")
        } else if let Some(pat) = input.get("pattern").and_then(Value::as_str) {
            let safe_pat = Diagnostics::redact_clip(pat, api_key, 80);
            format!("检索 {safe_pat}")
        } else {
            format!("查看本机环境（{tool_name}）")
        };
        out.steps.push((RepairStepKind::Read, text, None));
        return;
    }

    if matches!(
        lower.as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "notebookedit"
            | "write_file"
            | "writefile"
            | "replace"
            | "edit_file"
            | "apply_patch"
    ) {
        if let Some(p) = path_str {
            let fname = Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if fname == REPAIR_OUTCOME_FILE {
                out.steps.push((
                    RepairStepKind::Verify,
                    "整理本轮诊断结论".into(),
                    None,
                ));
                return;
            }
            push_unique_touched(state, out, p, home_dir, api_key);
            let short = Diagnostics::redact(&shorten_display_path(p, home_dir), api_key);
            out.steps
                .push((RepairStepKind::Write, format!("修改 {short}"), None));
        } else {
            out.steps
                .push((RepairStepKind::Write, format!("修改本机文件（{tool_name}）"), None));
        }
        return;
    }

    if matches!(
        lower.as_str(),
        "bash" | "shell" | "run_shell_command" | "execute_command" | "command"
    ) {
        if let Some(cmd) = input
            .get("command")
            .or_else(|| input.get("cmd"))
            .and_then(Value::as_str)
        {
            let kind = classify_shell_command(cmd);
            let inner = unwrap_shell_command(cmd);
            let safe_cmd = Diagnostics::redact_clip(inner, api_key, 100);
            let prefix = match kind {
                RepairStepKind::Read => "检查",
                RepairStepKind::Verify => "验证",
                RepairStepKind::Write => "执行",
                RepairStepKind::User => "补充",
            };
            out.steps.push((
                kind,
                format!("{prefix} {safe_cmd}"),
                Some(Diagnostics::redact_clip(cmd, api_key, 180)),
            ));
            return;
        }
    }

    out.steps.push((
        RepairStepKind::Read,
        format!("调用工具 {}", Diagnostics::redact_clip(tool_name, api_key, 60)),
        None,
    ));
}

/// 解析三大 CLI（Codex / Claude / Agy）的单行流式事件，提取脱敏步骤与修改文件路径。
pub fn parse_stream_line(
    engine: ComponentId,
    raw_line: &str,
    home_dir: &Path,
    api_key: Option<&str>,
    state: &mut StreamParseState,
) -> ParsedLineOutput {
    let mut out = ParsedLineOutput::default();
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return out;
    }

    let Ok(doc) = serde_json::from_str::<Value>(trimmed) else {
        return out;
    };
    let Some(obj) = doc.as_object() else {
        return out;
    };

    match engine {
        ComponentId::Codex => {
            let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if ev_type == "turn.completed" {
                out.terminal_signal = true;
                return out;
            }
            if ev_type == "turn.started" || ev_type == "item.started" {
                out.active_work_event = true;
            }
            if ev_type == "error" || ev_type == "turn.failed" {
                state.json_error = true;
                out.terminal_signal = true;
                if let Some(msg) = obj
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("error").and_then(|e| e.get("message")).and_then(Value::as_str))
                {
                    state.last_agent_message = Some(Diagnostics::redact_clip(msg, api_key, 320));
                }
                return out;
            }

            if let Some(item) = obj.get("item").and_then(Value::as_object) {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                match item_type {
                    "command_execution" => {
                        let dedup_key = if item_id.is_empty() {
                            None
                        } else {
                            Some(format!("codex-cmd:{item_id}"))
                        };
                        let already_seen = dedup_key
                            .as_ref()
                            .is_some_and(|k| !state.seen_item_ids.insert(k.clone()));
                        if !already_seen {
                            if let Some(cmd) = item.get("command").and_then(Value::as_str) {
                                let kind = classify_shell_command(cmd);
                                let inner = unwrap_shell_command(cmd);
                                let safe_cmd = Diagnostics::redact_clip(inner, api_key, 100);
                                let prefix = match kind {
                                    RepairStepKind::Read => "检查",
                                    RepairStepKind::Verify => "验证",
                                    RepairStepKind::Write => "执行",
                                    RepairStepKind::User => "补充",
                                };
                                out.steps.push((
                                    kind,
                                    format!("{prefix} {safe_cmd}"),
                                    Some(Diagnostics::redact_clip(cmd, api_key, 180)),
                                ));
                            }
                        }
                    }
                    "file_change" => {
                        let dedup_key = if item_id.is_empty() {
                            None
                        } else {
                            Some(format!("codex-file:{item_id}"))
                        };
                        let already_seen = dedup_key
                            .as_ref()
                            .is_some_and(|k| !state.seen_item_ids.insert(k.clone()));
                        if !already_seen {
                            if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                                for ch in changes {
                                    if let Some(p) = ch.get("path").and_then(Value::as_str) {
                                        let fname = Path::new(p)
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("");
                                        if fname == REPAIR_OUTCOME_FILE {
                                            out.steps.push((
                                                RepairStepKind::Verify,
                                                "整理本轮诊断结论".into(),
                                                None,
                                            ));
                                            continue;
                                        }
                                        push_unique_touched(state, &mut out, p, home_dir, api_key);
                                        let short = Diagnostics::redact(
                                            &shorten_display_path(p, home_dir),
                                            api_key,
                                        );
                                        out.steps.push((
                                            RepairStepKind::Write,
                                            format!("修改 {short}"),
                                            None,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    "agent_message" => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            let safe = Diagnostics::redact_clip(text.trim(), api_key, 320);
                            if !safe.is_empty() {
                                state.last_agent_message = Some(safe);
                            }
                        }
                    }
                    "mcp_tool_call" => {
                        let dedup_key = if item_id.is_empty() {
                            None
                        } else {
                            Some(format!("codex-mcp:{item_id}"))
                        };
                        let already_seen = dedup_key
                            .as_ref()
                            .is_some_and(|k| !state.seen_item_ids.insert(k.clone()));
                        if !already_seen {
                            if let Some(tool) = item.get("tool").and_then(Value::as_str) {
                                out.steps.push((
                                    RepairStepKind::Read,
                                    format!("调用工具 {}", Diagnostics::redact_clip(tool, api_key, 60)),
                                    None,
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        ComponentId::Claude => {
            let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "assistant" => {
                    if let Some(contents) = obj
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for block in contents {
                            let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                            if btype == "tool_use" {
                                out.active_work_event = true;
                                let bid = block.get("id").and_then(Value::as_str).unwrap_or("");
                                if !bid.is_empty()
                                    && !state.seen_item_ids.insert(format!("claude-tu:{bid}"))
                                {
                                    continue;
                                }
                                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                let input = block.get("input").unwrap_or(&Value::Null);
                                classify_tool_use(name, input, home_dir, api_key, state, &mut out);
                            } else if btype == "text" {
                                if let Some(txt) = block.get("text").and_then(Value::as_str) {
                                    let safe = Diagnostics::redact_clip(txt.trim(), api_key, 320);
                                    if !safe.is_empty() {
                                        state.last_agent_message = Some(safe);
                                    }
                                }
                            }
                        }
                    }
                }
                "result" => {
                    out.terminal_signal = true;
                    if obj.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                        state.json_error = true;
                    }
                    if let Some(res) = obj.get("result").and_then(Value::as_str) {
                        let safe = Diagnostics::redact_clip(res.trim(), api_key, 320);
                        if !safe.is_empty() {
                            state.last_agent_message = Some(safe);
                        }
                    }
                }
                _ => {}
            }
        }
        ComponentId::Agy => {
            let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "tool_use" => {
                    out.active_work_event = true;
                    let name = obj
                        .get("tool_name")
                        .or_else(|| obj.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let input = obj
                        .get("parameters")
                        .or_else(|| obj.get("input"))
                        .or_else(|| obj.get("args"))
                        .unwrap_or(&Value::Null);
                    classify_tool_use(name, input, home_dir, api_key, state, &mut out);
                }
                "assistant" | "message" => {
                    if let Some(contents) = obj
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for block in contents {
                            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                                out.active_work_event = true;
                                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                let input = block.get("input").unwrap_or(&Value::Null);
                                classify_tool_use(name, input, home_dir, api_key, state, &mut out);
                            }
                        }
                    } else if let Some(txt) = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                    {
                        let role = obj.get("role").and_then(Value::as_str).unwrap_or("assistant");
                        if role != "user" {
                            let safe = Diagnostics::redact_clip(txt.trim(), api_key, 320);
                            if !safe.is_empty() {
                                state.last_agent_message = Some(safe);
                            }
                        }
                    }
                }
                "result" => {
                    out.terminal_signal = true;
                    let status_bad = obj
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|st| {
                            st.eq_ignore_ascii_case("error") || st.eq_ignore_ascii_case("failed")
                        });
                    if status_bad
                        || obj.get("is_error").and_then(Value::as_bool).unwrap_or(false)
                        || obj.get("error").is_some_and(|e| !e.is_null())
                    {
                        state.json_error = true;
                    }
                    if let Some(resp) = obj
                        .get("response")
                        .or_else(|| obj.get("result"))
                        .and_then(Value::as_str)
                    {
                        let safe = Diagnostics::redact_clip(resp.trim(), api_key, 320);
                        if !safe.is_empty() {
                            state.last_agent_message = Some(safe);
                        }
                    }
                }
                "error" => {
                    out.terminal_signal = true;
                    state.json_error = true;
                    if let Some(msg) = obj.get("message").or_else(|| obj.get("error")).and_then(Value::as_str) {
                        state.last_agent_message = Some(Diagnostics::redact_clip(msg.trim(), api_key, 320));
                    }
                }
                _ => {
                    // 兼容旧版 Agy 单行 JSON 输出：{"response": "...", "status": "ok", "error": ...}
                    if obj.contains_key("response") || obj.contains_key("error") {
                        out.terminal_signal = true;
                        let (summary, err) = parse_agy_doctor_output(trimmed, "");
                        if err {
                            state.json_error = true;
                        }
                        let safe = Diagnostics::redact_clip(&summary, api_key, 320);
                        if !safe.is_empty() {
                            state.last_agent_message = Some(safe);
                        }
                    }
                }
            }
        }
        _ => {}
    }

    out
}

fn push_tail_line(buf: &mut String, line: &str) {
    if !buf.is_empty() {
        buf.push('\n');
    }
    buf.push_str(line);
    if buf.len() > MAX_TAIL_BUFFER_BYTES {
        let mut cut = buf.len() - MAX_TAIL_BUFFER_BYTES;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}

struct StreamLine {
    is_stderr: bool,
    line: String,
}

async fn read_bounded_lines<R: AsyncRead + Unpin>(
    reader: R,
    is_stderr: bool,
    tx: mpsc::Sender<StreamLine>,
) {
    let mut br = BufReader::new(reader);
    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut skipping_oversize = false;

    loop {
        let available = match br.fill_buf().await {
            Ok(b) if b.is_empty() => break,
            Ok(b) => b,
            Err(_) => break,
        };

        let mut consumed = 0usize;
        while consumed < available.len() {
            let slice = &available[consumed..];
            if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
                if !skipping_oversize {
                    let take = nl_pos.min(MAX_STREAM_LINE_BYTES.saturating_sub(line_buf.len()));
                    line_buf.extend_from_slice(&slice[..take]);
                }
                consumed += nl_pos + 1;
                skipping_oversize = false;
                if line_buf.ends_with(b"\r") {
                    line_buf.pop();
                }
                let text = String::from_utf8_lossy(&line_buf).into_owned();
                line_buf.clear();
                if tx.send(StreamLine { is_stderr, line: text }).await.is_err() {
                    return;
                }
            } else {
                if !skipping_oversize {
                    let remain = MAX_STREAM_LINE_BYTES.saturating_sub(line_buf.len());
                    if slice.len() <= remain {
                        line_buf.extend_from_slice(slice);
                    } else {
                        line_buf.extend_from_slice(&slice[..remain]);
                        skipping_oversize = true;
                    }
                }
                consumed = available.len();
            }
        }
        br.consume(consumed);
    }

    if !line_buf.is_empty() {
        if line_buf.ends_with(b"\r") {
            line_buf.pop();
        }
        let text = String::from_utf8_lossy(&line_buf).into_owned();
        let _ = tx.send(StreamLine { is_stderr, line: text }).await;
    }
}

enum ProcessStop {
    Exited(Option<i32>),
    CompletedAfterTerminalSignal,
    IdleTimeout,
    HardCapTimeout,
    Cancelled,
    Reoriented,
    WaitError(String),
}

struct StreamingRunOutput {
    stop: ProcessStop,
    stdout_tail: String,
    stderr_tail: String,
    parse_state: StreamParseState,
    emitted_steps: Vec<String>,
}

fn outcome_file_has_valid_json(outcome_path: &Path, api_key: &str) -> bool {
    fs::read_to_string(outcome_path)
        .ok()
        .and_then(|raw| parse_repair_outcome(&raw, Some(api_key)))
        .is_some()
}

#[allow(clippy::too_many_arguments)]
async fn run_engine_process_streaming<E>(
    mut cmd: Command,
    engine: ComponentId,
    home_dir: &Path,
    outcome_path: &Path,
    api_key: &str,
    watchdog: WatchdogConfig,
    signal_rx: &mut watch::Receiver<RepairControlState>,
    seen_reorient_gen: &mut u64,
    on_event: &mut E,
) -> Result<StreamingRunOutput, String>
where
    E: FnMut(DoctorEvent),
{
    let initial = *signal_rx.borrow();
    if initial.cancel {
        return Ok(StreamingRunOutput {
            stop: ProcessStop::Cancelled,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            parse_state: StreamParseState::default(),
            emitted_steps: Vec::new(),
        });
    }
    if initial.reorient_gen > *seen_reorient_gen {
        *seen_reorient_gen = initial.reorient_gen;
        return Ok(StreamingRunOutput {
            stop: ProcessStop::Reoriented,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            parse_state: StreamParseState::default(),
            emitted_steps: Vec::new(),
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {} 自愈进程失败: {e}", engine.title()))?;
    let mut tree_guard = crate::installer::proc_exec::ProcessTreeGuard::attach_kill_on_close(&child);

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (line_tx, mut line_rx) = mpsc::channel::<StreamLine>(128);

    let stdout_task = stdout.map(|out| {
        let tx = line_tx.clone();
        tokio::spawn(read_bounded_lines(out, false, tx))
    });
    let stderr_task = stderr.map(|err| {
        let tx = line_tx.clone();
        tokio::spawn(read_bounded_lines(err, true, tx))
    });
    drop(line_tx);

    let mut stdout_tail = String::new();
    let mut stderr_tail = String::new();
    let mut parse_state = StreamParseState::default();
    let mut emitted_steps: Vec<String> = Vec::new();
    let mut stream_closed = false;

    let idle_sleep = tokio::time::sleep(watchdog.idle_stall_timeout);
    let hard_sleep = tokio::time::sleep(watchdog.hard_safety_cap);
    let grace_sleep = tokio::time::sleep(Duration::from_secs(86_400));
    tokio::pin!(idle_sleep);
    tokio::pin!(hard_sleep);
    tokio::pin!(grace_sleep);

    let mut first_terminal_at: Option<tokio::time::Instant> = None;
    let mut grace_active = false;
    let poll_step = (watchdog.terminal_grace_idle / 3)
        .min(Duration::from_secs(1))
        .max(Duration::from_millis(80));
    let mut outcome_poll = tokio::time::interval(poll_step);
    outcome_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let stop = {
        let wait_fut = child.wait();
        tokio::pin!(wait_fut);

        loop {
            tokio::select! {
                biased;
                changed = signal_rx.changed() => {
                    if changed.is_ok() {
                        let sig = *signal_rx.borrow();
                        if sig.cancel {
                            break ProcessStop::Cancelled;
                        }
                        if sig.reorient_gen > *seen_reorient_gen {
                            *seen_reorient_gen = sig.reorient_gen;
                            break ProcessStop::Reoriented;
                        }
                    }
                }
                maybe_line = line_rx.recv(), if !stream_closed => {
                    match maybe_line {
                        Some(sl) => {
                            let now = tokio::time::Instant::now();
                            if !grace_active {
                                idle_sleep
                                    .as_mut()
                                    .reset(now + watchdog.idle_stall_timeout);
                            }
                            if sl.is_stderr {
                                // 纯 stderr 噪音绝不重置终态宽限期，防止孙进程刷屏无限续命至 300s
                                push_tail_line(&mut stderr_tail, &sl.line);
                            } else {
                                push_tail_line(&mut stdout_tail, &sl.line);
                                let parsed = parse_stream_line(
                                    engine,
                                    &sl.line,
                                    home_dir,
                                    Some(api_key),
                                    &mut parse_state,
                                );
                                if !parsed.new_touched_files.is_empty() {
                                    on_event(DoctorEvent::TouchedFiles(parsed.new_touched_files));
                                }
                                for (kind, text, detail) in parsed.steps {
                                    if emitted_steps.len() < 30 {
                                        emitted_steps.push(text.clone());
                                    }
                                    on_event(DoctorEvent::Step { kind, text, detail });
                                }
                                if parsed.terminal_signal {
                                    let first = *first_terminal_at.get_or_insert(now);
                                    let cap = first + watchdog.terminal_grace_max;
                                    let dl = (now + watchdog.terminal_grace_idle).min(cap);
                                    grace_sleep.as_mut().reset(dl);
                                    grace_active = true;
                                } else if parsed.active_work_event
                                    && grace_active
                                    && !outcome_file_has_valid_json(outcome_path, api_key)
                                {
                                    // 若确认模型正在发起新一轮工具调用且磁盘尚无合法终态协议文件，取消终态收割防止误杀
                                    first_terminal_at = None;
                                    grace_active = false;
                                } else if grace_active {
                                    if let Some(first) = first_terminal_at {
                                        let cap = first + watchdog.terminal_grace_max;
                                        let dl = (now + watchdog.terminal_grace_idle).min(cap);
                                        grace_sleep.as_mut().reset(dl);
                                    }
                                }
                            }
                        }
                        None => {
                            stream_closed = true;
                        }
                    }
                }
                status_res = &mut wait_fut => {
                    match status_res {
                        Ok(st) => break ProcessStop::Exited(st.code()),
                        Err(e) => break ProcessStop::WaitError(e.to_string()),
                    }
                }
                _ = outcome_poll.tick(), if !grace_active => {
                    if outcome_file_has_valid_json(outcome_path, api_key) {
                        let now = tokio::time::Instant::now();
                        let first = *first_terminal_at.get_or_insert(now);
                        let cap = first + watchdog.terminal_grace_max;
                        let dl = (now + watchdog.terminal_grace_idle).min(cap);
                        grace_sleep.as_mut().reset(dl);
                        grace_active = true;
                    }
                }
                _ = &mut grace_sleep, if grace_active => {
                    break ProcessStop::CompletedAfterTerminalSignal;
                }
                _ = &mut idle_sleep => {
                    break ProcessStop::IdleTimeout;
                }
                _ = &mut hard_sleep => {
                    break ProcessStop::HardCapTimeout;
                }
            }
        }
    };

    match stop {
        ProcessStop::Exited(_) => {
            // 进程已自然退出，短暂排空管道中尚未读完的尾部事件行，避免丢失最终 result/file_change
            let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
            while !stream_closed {
                let Ok(maybe_line) = tokio::time::timeout_at(drain_deadline, line_rx.recv()).await
                else {
                    break;
                };
                let Some(sl) = maybe_line else {
                    break;
                };
                if sl.is_stderr {
                    push_tail_line(&mut stderr_tail, &sl.line);
                } else {
                    push_tail_line(&mut stdout_tail, &sl.line);
                    let parsed = parse_stream_line(
                        engine,
                        &sl.line,
                        home_dir,
                        Some(api_key),
                        &mut parse_state,
                    );
                    if !parsed.new_touched_files.is_empty() {
                        on_event(DoctorEvent::TouchedFiles(parsed.new_touched_files));
                    }
                    for (kind, text, detail) in parsed.steps {
                        if emitted_steps.len() < 30 {
                            emitted_steps.push(text.clone());
                        }
                        on_event(DoctorEvent::Step { kind, text, detail });
                    }
                }
            }
        }
        _ => {
            // 终态宽限到期或非自然退出（取消 / 纠偏 / 僵死 / 安全上限）：一次性清扫整棵进程树，绝不残留 Windows 孤儿孙进程
            tree_guard.terminate_tree();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        }
    }

    if let Some(t) = stdout_task {
        t.abort();
    }
    if let Some(t) = stderr_task {
        t.abort();
    }

    Ok(StreamingRunOutput {
        stop,
        stdout_tail,
        stderr_tail,
        parse_state,
        emitted_steps,
    })
}

fn build_round_prompt(fault: &FaultContext, engine: ComponentId) -> String {
    let artifact_clause = match &fault.offline_artifact_path {
        Some(path) => format!(
            "- 本地已校验制品路径：`{}`（如需重新安装或落盘，必须优先使用此本地文件，禁止随意下载来源不明的第三方包）\n",
            path.display()
        ),
        None => "- 当前阶段尚无本地成品（如为下载/网络/环境异常，请排查系统代理、缓存目录权限、磁盘或锁占后恢复可用环境，不要伪造目标二进制）\n".to_owned(),
    };

    let log_clause = match &fault.log_file_path {
        Some(path) => format!(
            "- 完整安装日志路径：`{}`；同时当前沙箱内 `recent-install.log` 保存了最新脱敏日志快照\n",
            path.display()
        ),
        None => "- 当前沙箱内 `recent-install.log` 保存了最新脱敏安装日志快照\n".to_owned(),
    };

    let home_path_clause = if engine == ComponentId::Agy {
        format!(
            "- 注意：你当前运行在隔离沙箱中，操作用户目录时请务必使用绝对路径 `{}`，不要使用 `~` 或 `$HOME`\n",
            fault.home_dir.display()
        )
    } else {
        String::new()
    };

    let criteria_lines = if fault.acceptance_criteria.is_empty() {
        "  1. 修复触发本次报错的真实根因，使安装流程可继续通过确定性验证".to_owned()
    } else {
        fault
            .acceptance_criteria
            .iter()
            .enumerate()
            .map(|(i, item)| format!("  {}. {}", i + 1, item))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let skill_clause = if fault
        .skill_markdown
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "- **排障规范 SKILL（必读）**：当前沙箱内 `REPAIR_SKILL.md` 包含服务端下发的最新 Token Matrix 排障手册与配置规范，请先阅读并严格遵循其中步骤！\n"
            .to_owned()
    } else {
        String::new()
    };

    let all_images = collect_all_fault_images(fault);
    let image_clause = if !all_images.is_empty() {
        let paths = all_images
            .iter()
            .map(|p| format!("`{}`", p.display()))
            .collect::<Vec<_>>()
            .join("、");
        format!(
            "- **用户附带的问题截图（请务必查看分析）**：{paths}（请直接读取/查看这些截图中的报错与界面信息）\n"
        )
    } else {
        String::new()
    };

    let conversation_clause = if !fault.conversation.is_empty() {
        let turns = fault
            .conversation
            .iter()
            .enumerate()
            .map(|(i, t)| format!("  {}. 问：{}\n     用户答：{}", i + 1, t.question, t.user_reply))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n【用户已回答的确认问题（请直接按此决定推进，不要重复提问）】\n{turns}\n")
    } else {
        String::new()
    };

    let notes_clause = if !fault.user_notes.is_empty() {
        let notes = fault
            .user_notes
            .iter()
            .enumerate()
            .map(|(i, n)| format!("  {}. {}", i + 1, n.text))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n【用户最新补充的线索（优先级最高，请立刻结合这些新信息调整排查方向）】\n{notes}\n")
    } else {
        String::new()
    };

    let prior_steps_clause = if !fault.prior_steps_summary.is_empty() {
        let steps = fault
            .prior_steps_summary
            .iter()
            .take(12)
            .map(|s| format!("  - {s}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n【刚才已执行过的部分排查动作（避免无意义重复）】\n{steps}\n")
    } else {
        String::new()
    };

    let retry_clause = if fault.round > 1 {
        format!(
            "\n重要：当前已是第 {}/{} 轮自愈尝试！请务必先阅读 `fault-context.json` 中的 `previousAttempts`，\
             查看前面每一轮的 `engine`、`verifierError` 与 `aiSummary`。\
             严禁重复上一轮已经失败的同一操作，必须基于新的验证失败信息深入定位真正根因并换方案彻底解决！\n",
            fault.round, fault.max_rounds
        )
    } else {
        String::new()
    };

    let outcome_file = if fault.outcome_file.trim().is_empty() {
        REPAIR_OUTCOME_FILE
    } else {
        fault.outcome_file.as_str()
    };

    let protocol_clause = if fault.interactive {
        format!(
            "\n【系统结束与交互协议（最高优先级，必须遵守）】\n\
             你拥有自主结束权，进程不会因 120s 硬超时被强杀。请在退出前于当前工作目录写入 `{outcome_file}`（纯 JSON）：\n\
             - 情况 A（已修好，请求确定性终验）：\n\
               `{{\"status\":\"fixed\",\"summary\":\"一句话说明根因与改动\",\"touchedFiles\":[\"修改过的宿主机文件路径\"]}}`\n\
             - 情况 B（必须请用户拍板或配合，如卸载外部旧程序、修改用户代理偏好、多路径取舍、需关闭杀软/点系统弹窗）：\n\
               `{{\"status\":\"need_user\",\"summary\":\"已排查到卡点\",\"question\":\"一句话清晰提问\",\"options\":[{{\"id\":\"opt1\",\"label\":\"简短单行方案（推荐）\",\"recommended\":true,\"danger\":false}},{{\"id\":\"opt2\",\"label\":\"其他方案\",\"recommended\":false,\"danger\":false}}],\"allowFreeText\":true}}`\n\
               写完 `need_user` 后请**立刻正常退出**，系统会自动把选项卡片呈给用户并带着回复唤起你继续；**严禁**只在文本回复里反问而不写 `{outcome_file}`！\n\
               常规、安全、可逆的排查与配置修复请直接自主完成，不要为琐事打扰用户。\n\
             - 情况 C（确认属于外部不可修复问题，如账号被封、物理断网、硬件权限锁死）：\n\
               `{{\"status\":\"unfixable\",\"summary\":\"清晰说明具体外部阻碍与用户可采取的下一步\",\"touchedFiles\":[]}}`"
        )
    } else {
        format!(
            "\n【系统结束与交互协议（最高优先级，必须遵守）】\n\
             **当前为无人值守模式，用户无法回复你的任何问题！严禁输出 `need_user`，严禁向用户提问或等待确认。**\n\
             遇到配置或路径取舍时，一律采用最保守、无损、可恢复原配置的方案自主完成修复。\n\
             退出前请在当前工作目录写入 `{outcome_file}`（纯 JSON）：\n\
             - 已修好并请求确定性终验：`{{\"status\":\"fixed\",\"summary\":\"一句话说明根因与改动\",\"touchedFiles\":[\"修改过的宿主机文件路径\"]}}`\n\
             - 确认外部不可修复：`{{\"status\":\"unfixable\",\"summary\":\"清晰说明具体外部阻碍\",\"touchedFiles\":[]}}`"
        )
    };

    let probe_tag = fault
        .probe_nonce
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| format!("（安装诊断会话标识：`{n}`）"))
        .unwrap_or_default();

    let codex_guard_clause = if fault.component == ComponentId::Codex {
        "\n7. **Codex 生图与配置红线**：排查 Codex/Orca 生图报拒绝当前密钥或缺少 `OPENAI_API_KEY` 时，只允许检查并补齐 `~/.codex/config.toml` 四要素（`base_url` 含 `/v1`、`requires_openai_auth = false`、`experimental_bearer_token` 非空、`http_headers` 含非空 `x-openai-actor-authorization`）与 `[features].image_generation = true` 并清理 `~/.cc-switch/cc-switch.db` 历史重复 Token Matrix 旧卡（绝不删第三方中转卡）；**严禁设置全局 `OPENAI_API_KEY` 环境变量或修改 `.system/imagegen`**；完成后提醒用户重启已打开的 Codex Desktop / Orca 以加载最新 `config.toml`。"
    } else {
        ""
    };

    format!(
        "你是 Token Matrix 桌面安装器的 AI 兜底自愈引擎（当前执行引擎：{}），当前为第 {}/{} 轮排障{}。\n\
         \n\
         【要解决的目标】\n\
         - 组件：{}（阶段：`{}`）\n\
         - 最终目标：{}\n\
         - 当前最新确定性报错：`{}`\n\
         \n\
         【退出后确定性验证器会立刻执行的硬验收条件】\n\
         {}\n\
         \n\
         【你可以查看的现场信息】\n\
         - `fault-context.json`：包含全部组件实时安装进度（`installProgress`）、历史尝试记录（`previousAttempts`）、受管目录 `{}`、用户主目录 `{}`\n\
         {}{}{}{}{}{}{}{}{}\
         \n\
         【严格约束】\n\
         1. 直接在本机实际排查并动手修复根因（例如清理残留进程锁、修复目录/文件权限、修复损坏配置冲突、排除异常代理/环境变量/第三方 MCP 干扰、或使用本地制品完成部署）；\n\
         2. 严禁修改、读取或输出任何 API Key / Token / 密码明文；\n\
         3. 严禁通过写假文件、空脚本或跳过检查来伪造成功，你的改动退出后会立即由独立的确定性验证器真实验收；\n\
         4. 禁止在排查脚本中用 curl / python / urllib 等方式私自直连 Token Matrix 网关测模型（若确需命令验证且存在安装诊断会话标识，必须携带请求头 `X-TM-Install-Probe: <nonce>`）；\n\
         5. 若确认报错来自云端网关或上游通道本身（如 `agent executor error` / 502 / 503 / 504 / 429 / 账号余额不足）而非本机配置问题，严禁盲目重装或替换本机二进制，立即写出 `status=\"unfixable\"` 并退出；\n\
         6. 修改用户既有配置前优先保留 `.orig` 或不破坏原备份，完成后写好 `{}` 并立即退出。{}{}",
        engine.title(),
        fault.round,
        fault.max_rounds,
        probe_tag,
        fault.component_title,
        fault.stage,
        fault.goal,
        fault.deterministic_error,
        criteria_lines,
        fault.managed_bin_dir.display(),
        fault.home_dir.display(),
        skill_clause,
        image_clause,
        home_path_clause,
        log_clause,
        artifact_clause,
        conversation_clause,
        notes_clause,
        prior_steps_clause,
        retry_clause,
        outcome_file,
        codex_guard_clause,
        protocol_clause,
    )
}

fn is_doctor_auth_fatal(stderr: &str, stdout: &str) -> bool {
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    (combined.contains("401") || combined.contains("unauthorized") || combined.contains("authentication_error"))
        && (combined.contains("invalid_api_key")
            || combined.contains("invalid api key")
            || combined.contains("invalid x-api-key")
            || combined.contains("invalid bearer")
            || combined.contains("authentication failed"))
}

/// 多引擎闭环自愈入口：
/// - 严格按 `Codex CLI -> Claude Code -> Antigravity CLI` 优先级从本机已安装/可用的 CLI 中选择自愈引擎；
/// - 某引擎自身缺失、启动失败或执行异常时自动无缝切换至下一顺位可用 CLI；
/// - 每轮执行完毕后必须回交独立确定性验证器 `verify_fn` 复验，杜绝 AI 自说自话。
pub async fn repair_with_ai_loop<T, P, R, F, Fut>(
    bundle: &OfflineBundle,
    base_fault: FaultContext,
    api_key: &str,
    candidates: &[DoctorCandidate],
    avoid_broken_component: Option<ComponentId>,
    log: &Diagnostics,
    progress_provider: P,
    on_round_start: R,
    verify_fn: F,
) -> Result<T, String>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    R: Fn(u32, u32),
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let engines = resolve_doctor_engines(
        bundle,
        &base_fault.managed_bin_dir,
        candidates,
        avoid_broken_component,
    )
    .await;
    if engines.is_empty() {
        return Err("当前本机无可用的 AI 自愈 CLI（Codex / Claude Code / Antigravity CLI 均未就绪）".into());
    }
    repair_with_ai_loop_using_engines(
        &engines,
        base_fault,
        api_key,
        log,
        progress_provider,
        on_round_start,
        verify_fn,
    )
    .await
}

pub async fn repair_with_ai_loop_using_engines<T, P, R, F, Fut>(
    engines: &[ResolvedDoctorEngine],
    fault: FaultContext,
    api_key: &str,
    log: &Diagnostics,
    progress_provider: P,
    on_round_start: R,
    verify_fn: F,
) -> Result<T, String>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    R: Fn(u32, u32),
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    repair_with_ai_loop_using_engines_with_engine_cb(
        engines,
        fault,
        api_key,
        log,
        progress_provider,
        |r, max, _| on_round_start(r, max),
        verify_fn,
    )
    .await
    .map(|(val, _, _)| val)
}

pub async fn repair_with_ai_loop_using_engines_with_engine_cb<T, P, R, F, Fut>(
    engines: &[ResolvedDoctorEngine],
    mut fault: FaultContext,
    api_key: &str,
    log: &Diagnostics,
    progress_provider: P,
    mut on_round_start: R,
    verify_fn: F,
) -> Result<(T, ComponentId, u32), String>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    R: FnMut(u32, u32, ComponentId),
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    fault.interactive = false;
    let (_tx, mut rx) = watch::channel(RepairControlState::default());
    repair_with_ai_session(
        engines,
        fault,
        api_key,
        log,
        WatchdogConfig::unattended(),
        &mut rx,
        progress_provider,
        move |ev| {
            if let DoctorEvent::RoundStart {
                round,
                max_rounds,
                engine,
            } = ev
            {
                on_round_start(round, max_rounds, engine);
            }
        },
        Vec::new,
        |_q| async { Err(UserWaitAbort::Cancelled) },
        verify_fn,
    )
    .await
    .map(|outcome| (outcome.value, outcome.engine, outcome.rounds))
    .map_err(RepairLoopError::into_message)
}

/// 统一流式交互/非交互多引擎自愈会话主循环：
/// - 流式消费 Codex / Claude / Agy 输出并推送脱敏步骤和宿主机改动文件；
/// - 活跃心跳看门狗（无 120s 硬超时）；
/// - 支持 `repair-outcome.json` 三态（`fixed` / `need_user` / `unfixable`）；
/// - 支持用户随时 `Cancel` 与不扣轮次的 `Reorient` 纠偏。
#[allow(clippy::too_many_arguments)]
pub async fn repair_with_ai_session<T, P, E, N, W, WFut, F, Fut>(
    engines: &[ResolvedDoctorEngine],
    mut fault: FaultContext,
    api_key: &str,
    log: &Diagnostics,
    watchdog: WatchdogConfig,
    signal_rx: &mut watch::Receiver<RepairControlState>,
    progress_provider: P,
    mut on_event: E,
    mut drain_pending_notes: N,
    mut wait_for_user_reply: W,
    mut verify_fn: F,
) -> Result<RepairSessionOutcome<T>, RepairLoopError>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    E: FnMut(DoctorEvent),
    N: FnMut() -> Vec<RepairUserNote>,
    W: FnMut(RepairPendingQuestion) -> WFut,
    WFut: Future<Output = Result<UserReplyPayload, UserWaitAbort>>,
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    if engines.is_empty() {
        return Err(RepairLoopError::Failed {
            message: "未提供可用的 AI 自愈引擎".into(),
            engine: None,
            rounds: 0,
            summary: "未提供可用的 AI 自愈引擎".into(),
            touched_files: Vec::new(),
        });
    }

    let sandbox = tempfile::Builder::new()
        .prefix("tm-ai-doctor-")
        .tempdir()
        .map_err(|e| RepairLoopError::Failed {
            message: format!("创建 AI 隔离排障沙箱失败: {e}"),
            engine: None,
            rounds: 0,
            summary: format!("创建 AI 隔离排障沙箱失败: {e}"),
            touched_files: Vec::new(),
        })?;

    if let Some(skill_md) = fault
        .skill_markdown
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let _ = fs::write(sandbox.path().join("REPAIR_SKILL.md"), skill_md);
    }

    let max_rounds = fault.max_rounds.max(1);
    fault.max_rounds = max_rounds;
    fault.recent_log_file = "recent-install.log".into();
    if fault.outcome_file.trim().is_empty() {
        fault.outcome_file = REPAIR_OUTCOME_FILE.into();
    }
    let outcome_path = sandbox.path().join(&fault.outcome_file);
    let initially_interactive = fault.interactive;

    let mut current_error = Diagnostics::redact(&fault.deterministic_error, Some(api_key));
    let mut history: Vec<RepairAttemptRecord> = Vec::new();
    let mut all_touched_files: Vec<String> = Vec::new();
    let total_started = Instant::now();
    let mut engine_idx = 0usize;
    let mut round = 1u32;
    let mut user_turns = 0u32;
    let mut reorient_count = 0u32;
    let mut seen_reorient_gen = signal_rx.borrow().reorient_gen;

    while round <= max_rounds && engine_idx < engines.len() {
        if signal_rx.borrow().cancel {
            return Err(RepairLoopError::Cancelled);
        }

        // 吸纳尚未注入的用户补充线索
        let fresh_notes = drain_pending_notes();
        if !fresh_notes.is_empty() {
            fault.user_notes.extend(fresh_notes);
        }

        let active = &engines[engine_idx];
        on_event(DoctorEvent::RoundStart {
            round,
            max_rounds,
            engine: active.engine,
        });

        fault.round = round;
        fault.interactive = initially_interactive && user_turns < MAX_USER_TURNS;
        fault.deterministic_error = current_error.clone();
        fault.install_progress = progress_provider();
        fault.previous_attempts = history.clone();

        let recent_logs = log.report_logs(Some(api_key));
        let _ = fs::write(sandbox.path().join("recent-install.log"), recent_logs);

        // 每轮启动前清除旧协议结果文件，避免误读上一轮残留
        let _ = fs::remove_file(&outcome_path);

        let fault_json_path = sandbox.path().join("fault-context.json");
        fs::write(
            &fault_json_path,
            serde_json::to_vec_pretty(&fault).unwrap_or_default(),
        )
        .map_err(|e| RepairLoopError::Failed {
            message: format!("写入故障上下文失败: {e}"),
            engine: Some(active.engine),
            rounds: round,
            summary: format!("写入故障上下文失败: {e}"),
            touched_files: all_touched_files.clone(),
        })?;

        let prompt = build_round_prompt(&fault, active.engine);
        let summary_file = sandbox
            .path()
            .join(format!("round-{round}-{}-summary.txt", active.engine.as_str()));
        let _ = fs::remove_file(&summary_file);

        log.write_stage(
            "WARN",
            "doctor.trigger",
            format!(
                "[{} 自愈 第 {round}/{max_rounds} 轮] 组件={} 阶段={} 模型={} 来源={} 交互={} 当前异常={}",
                active.engine.title(),
                fault.component_title,
                fault.stage,
                active.model,
                if active.from_installed {
                    "已安装CLI"
                } else {
                    "内置制品"
                },
                fault.interactive,
                Diagnostics::excerpt(&current_error, Some(api_key), 240)
            ),
            Some(api_key),
        );

        let round_started = Instant::now();
        let cmd = match build_engine_command(
            active,
            sandbox.path(),
            &fault,
            api_key,
            &prompt,
            &summary_file,
        ) {
            Ok(cmd) => cmd,
            Err(prep_err) => {
                if engine_idx + 1 < engines.len() {
                    let next = &engines[engine_idx + 1];
                    log.write_stage(
                        "WARN",
                        "doctor.failover",
                        format!(
                            "[AI 自愈切换] {} 沙箱初始化失败 ({prep_err})，自动切换至 {}",
                            active.engine.title(),
                            next.engine.title()
                        ),
                        Some(api_key),
                    );
                    engine_idx += 1;
                    continue;
                }
                return Err(RepairLoopError::Failed {
                    message: prep_err.clone(),
                    engine: Some(active.engine),
                    rounds: round,
                    summary: prep_err,
                    touched_files: all_touched_files,
                });
            }
        };

        let run_out = match run_engine_process_streaming(
            cmd,
            active.engine,
            &fault.home_dir,
            &outcome_path,
            api_key,
            watchdog,
            signal_rx,
            &mut seen_reorient_gen,
            &mut on_event,
        )
        .await
        {
            Ok(out) => out,
            Err(spawn_msg) => {
                let elapsed_ms = round_started.elapsed().as_millis() as u64;
                if engine_idx + 1 < engines.len() {
                    let next = &engines[engine_idx + 1];
                    history.push(RepairAttemptRecord {
                        engine: active.engine.as_str().to_owned(),
                        round,
                        elapsed_ms,
                        exit_code: None,
                        ai_summary: spawn_msg.clone(),
                        verifier_error: current_error.clone(),
                    });
                    log.write_stage(
                        "WARN",
                        "doctor.failover",
                        format!(
                            "[AI 自愈切换] {spawn_msg}，自动切换至 {}",
                            next.engine.title()
                        ),
                        Some(api_key),
                    );
                    engine_idx += 1;
                    continue;
                }
                log.record_task_summary(
                    DoctorTaskRecord {
                        component: fault.component.as_str().to_owned(),
                        stage: fault.stage.to_owned(),
                        deterministic_error: current_error.clone(),
                        doctor_triggered: true,
                        doctor_engine: Some(active.engine.as_str().to_owned()),
                        engine_source: Some(active.engine_source_tag().to_owned()),
                        trigger_code: None,
                        post_verify_passed: Some(false),
                        doctor_model: Some(active.model.clone()),
                        outcome: "spawn_error".into(),
                        rounds: round,
                        exit_code: None,
                        elapsed_ms,
                        summary: spawn_msg.clone(),
                    },
                    Some(api_key),
                );
                return Err(RepairLoopError::Failed {
                    message: spawn_msg.clone(),
                    engine: Some(active.engine),
                    rounds: round,
                    summary: spawn_msg,
                    touched_files: all_touched_files,
                });
            }
        };

        let elapsed_ms = round_started.elapsed().as_millis() as u64;
        for f in &run_out.parse_state.touched_files {
            if !all_touched_files.iter().any(|existing| existing == f) {
                all_touched_files.push(f.clone());
            }
        }

        // 处理取消与用户触发的不扣轮次纠偏重算
        match run_out.stop {
            ProcessStop::Cancelled => {
                log.write_stage(
                    "INFO",
                    "doctor.cancelled",
                    format!("[{} 自愈已停止] 用户主动中止本轮排障", active.engine.title()),
                    Some(api_key),
                );
                return Err(RepairLoopError::Cancelled);
            }
            ProcessStop::Reoriented => {
                let extra_notes = drain_pending_notes();
                if !extra_notes.is_empty() {
                    fault.user_notes.extend(extra_notes);
                }
                for s in run_out.emitted_steps {
                    if fault.prior_steps_summary.len() < 20 {
                        fault.prior_steps_summary.push(s);
                    }
                }
                if reorient_count < MAX_REORIENTS {
                    reorient_count += 1;
                    log.write_stage(
                        "INFO",
                        "doctor.reorient",
                        format!(
                            "[{} 自愈纠偏 第 {reorient_count}/{MAX_REORIENTS} 次] 按用户新线索不扣轮次重新开始第 {round} 轮",
                            active.engine.title()
                        ),
                        Some(api_key),
                    );
                    on_event(DoctorEvent::PhaseMessage(
                        "已结合你的新线索调整修复方案...".into(),
                    ));
                    continue;
                }
            }
            _ => {}
        }

        // 读取 AI 写入的 repair-outcome.json（若存在）
        let parsed_outcome = fs::read_to_string(&outcome_path)
            .ok()
            .and_then(|raw| parse_repair_outcome(&raw, Some(api_key)));

        if let Some(outcome) = &parsed_outcome {
            let mut newly_added = Vec::new();
            for f in &outcome.touched_files {
                let short = shorten_display_path(f, &fault.home_dir);
                if !all_touched_files.iter().any(|existing| existing == &short) {
                    all_touched_files.push(short.clone());
                    newly_added.push(short);
                }
            }
            if !newly_added.is_empty() {
                on_event(DoctorEvent::TouchedFiles(newly_added));
            }
        }

        let (exit_code, mut ai_summary, fatal_auth, engine_errored) = match run_out.stop {
            ProcessStop::Exited(code) => {
                let (fallback_summary, json_error_fallback) = extract_engine_summary(
                    active.engine,
                    &summary_file,
                    &run_out.stdout_tail,
                    &run_out.stderr_tail,
                    api_key,
                );
                let safe_summary = parsed_outcome
                    .as_ref()
                    .map(|o| o.summary.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| run_out.parse_state.last_agent_message.clone())
                    .unwrap_or(fallback_summary);
                let ok_exit = code == Some(0);
                let auth_dead = !ok_exit
                    && is_doctor_auth_fatal(&run_out.stderr_tail, &run_out.stdout_tail);
                let errored = !ok_exit || run_out.parse_state.json_error || json_error_fallback;
                (code, safe_summary, auth_dead, errored)
            }
            ProcessStop::CompletedAfterTerminalSignal => {
                // 已捕获流式终态或合法 repair-outcome.json 后在宽限期内主动收割残留孙进程树：
                // 视为本轮正常完成，不将健康引擎误判为故障切换。
                let (fallback_summary, json_error_fallback) = extract_engine_summary(
                    active.engine,
                    &summary_file,
                    &run_out.stdout_tail,
                    &run_out.stderr_tail,
                    api_key,
                );
                let safe_summary = parsed_outcome
                    .as_ref()
                    .map(|o| o.summary.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| run_out.parse_state.last_agent_message.clone())
                    .unwrap_or(fallback_summary);
                let errored = run_out.parse_state.json_error || json_error_fallback;
                (Some(0), safe_summary, false, errored)
            }
            ProcessStop::IdleTimeout => (
                None,
                format!(
                    "本轮进程连续 {} 秒无任何输出（疑似挂起），已中止并准备重试",
                    watchdog.idle_stall_timeout.as_secs()
                ),
                false,
                true,
            ),
            ProcessStop::HardCapTimeout => (
                None,
                format!(
                    "本轮排障达到 {} 秒安全上限，已中止并准备重试",
                    watchdog.hard_safety_cap.as_secs()
                ),
                false,
                true,
            ),
            ProcessStop::WaitError(e) => (None, format!("等待子进程状态失败: {e}"), false, true),
            ProcessStop::Cancelled | ProcessStop::Reoriented => (
                None,
                "已达到单次会话最大纠偏重算次数，转入常规验证".into(),
                false,
                false,
            ),
        };

        // 处理 AI 主动提问（need_user）
        if let Some(outcome) = &parsed_outcome {
            if outcome.status == RepairOutcomeStatus::NeedUser {
                if fault.interactive {
                    if let Some(q_text) = outcome.question.clone().filter(|q| !q.is_empty()) {
                        let pending_q = RepairPendingQuestion {
                            id: format!("q-{}", user_turns + 1),
                            question: q_text.clone(),
                            options: outcome.options.clone(),
                            allow_free_text: outcome.allow_free_text,
                        };
                        log.write_stage(
                            "INFO",
                            "doctor.need_user",
                            format!(
                                "[{} 发起提问 第 {}/{} 次] {}",
                                active.engine.title(),
                                user_turns + 1,
                                MAX_USER_TURNS,
                                Diagnostics::excerpt(&q_text, Some(api_key), 180)
                            ),
                            Some(api_key),
                        );
                        on_event(DoctorEvent::WaitingUser(pending_q.clone()));
                        match wait_for_user_reply(pending_q).await {
                            Ok(reply) => {
                                user_turns += 1;
                                fault.conversation.push(RepairConversationTurn {
                                    question: q_text,
                                    user_reply: Diagnostics::redact(&reply.reply_text, Some(api_key)),
                                    image_paths: reply.image_paths,
                                });
                                let extra_notes = drain_pending_notes();
                                if !extra_notes.is_empty() {
                                    fault.user_notes.extend(extra_notes);
                                }
                                // 问答不扣减失败轮次，立刻带入答复续跑
                                continue;
                            }
                            Err(UserWaitAbort::Cancelled) => {
                                return Err(RepairLoopError::Cancelled);
                            }
                        }
                    }
                } else {
                    ai_summary = format!(
                        "违规在非交互模式下请求用户输入（{}）；下一轮严禁提问，必须自主采用最保守无损方案修完",
                        outcome.summary
                    );
                }
            }
        }

        // 无论 AI 宣告 fixed / unfixable 还是自然退出，均强制回交独立确定性验证器真实验收
        on_event(DoctorEvent::Verifying {
            round,
            engine: active.engine,
        });
        on_event(DoctorEvent::Step {
            kind: RepairStepKind::Verify,
            text: format!("正在执行 {} 独立确定性验收...", fault.component_title),
            detail: None,
        });

        match verify_fn(round).await {
            Ok(verified) => {
                let done_summary = format!(
                    "[{}] 第 {round}/{max_rounds} 轮自愈后通过确定性复验 | {}",
                    active.engine.title(),
                    ai_summary
                );
                log.record_task_summary(
                    DoctorTaskRecord {
                        component: fault.component.as_str().to_owned(),
                        stage: fault.stage.to_owned(),
                        deterministic_error: fault.deterministic_error.clone(),
                        doctor_triggered: true,
                        doctor_engine: Some(active.engine.as_str().to_owned()),
                        engine_source: Some(active.engine_source_tag().to_owned()),
                        trigger_code: None,
                        post_verify_passed: Some(true),
                        doctor_model: Some(active.model.clone()),
                        outcome: "healed".into(),
                        rounds: round,
                        exit_code,
                        elapsed_ms: total_started.elapsed().as_millis() as u64,
                        summary: done_summary.clone(),
                    },
                    Some(api_key),
                );
                log.write_stage(
                    "INFO",
                    "doctor.done",
                    format!(
                        "[{} 自愈成功] {} 在第 {round}/{max_rounds} 轮通过独立确定性复验 ({} ms)",
                        active.engine.title(),
                        fault.component_title,
                        total_started.elapsed().as_millis()
                    ),
                    Some(api_key),
                );
                return Ok(RepairSessionOutcome {
                    value: verified,
                    engine: active.engine,
                    rounds: round,
                    summary: ai_summary,
                    touched_files: all_touched_files,
                });
            }
            Err(verify_err) => {
                let safe_verify_err = Diagnostics::redact(&verify_err, Some(api_key));

                // 若独立确定性复验触发余额不足或订阅配额/时段窗口触顶，立即早停，绝不空耗后续轮次额度
                if crate::models::is_quota_or_subscription_limit_text(&verify_err) {
                    log.write_stage(
                        "INFO",
                        "doctor.stop_billing",
                        format!(
                            "[{} 计费/配额早停] {} 在第 {round}/{max_rounds} 轮复验命中余额或订阅配额限制，停止后续重试",
                            active.engine.title(),
                            fault.component_title
                        ),
                        Some(api_key),
                    );
                    return Err(RepairLoopError::Failed {
                        message: safe_verify_err.clone(),
                        engine: Some(active.engine),
                        rounds: round,
                        summary: safe_verify_err,
                        touched_files: all_touched_files,
                    });
                }

                // 若 AI 明确宣告 unfixable 且确定性终验也确认未通过，体面提前收尾不再空耗剩余轮次
                if parsed_outcome
                    .as_ref()
                    .is_some_and(|o| o.status == RepairOutcomeStatus::Unfixable)
                {
                    let reason = if ai_summary.trim().is_empty() {
                        safe_verify_err.clone()
                    } else {
                        ai_summary.clone()
                    };
                    log.record_task_summary(
                        DoctorTaskRecord {
                            component: fault.component.as_str().to_owned(),
                            stage: fault.stage.to_owned(),
                            deterministic_error: safe_verify_err,
                            doctor_triggered: true,
                            doctor_engine: Some(active.engine.as_str().to_owned()),
                            engine_source: Some(active.engine_source_tag().to_owned()),
                            trigger_code: None,
                            post_verify_passed: Some(false),
                            doctor_model: Some(active.model.clone()),
                            outcome: "unfixable".into(),
                            rounds: round,
                            exit_code,
                            elapsed_ms: total_started.elapsed().as_millis() as u64,
                            summary: reason.clone(),
                        },
                        Some(api_key),
                    );
                    return Err(RepairLoopError::Failed {
                        message: reason.clone(),
                        engine: Some(active.engine),
                        rounds: round,
                        summary: reason,
                        touched_files: all_touched_files,
                    });
                }

                history.push(RepairAttemptRecord {
                    engine: active.engine.as_str().to_owned(),
                    round,
                    elapsed_ms,
                    exit_code,
                    ai_summary: ai_summary.clone(),
                    verifier_error: safe_verify_err.clone(),
                });
                current_error = safe_verify_err.clone();

                log.write_stage(
                    "WARN",
                    "doctor.round_retry",
                    format!(
                        "[{} 自愈 第 {round}/{max_rounds} 轮未通过复验] component={} exit={:?} ({}ms) ai={} verify_err={}",
                        active.engine.title(),
                        fault.component.as_str(),
                        exit_code,
                        elapsed_ms,
                        Diagnostics::excerpt(&ai_summary, Some(api_key), 220),
                        Diagnostics::excerpt(&safe_verify_err, Some(api_key), 260),
                    ),
                    Some(api_key),
                );

                // 当前引擎执行报错（非零退出/空闲僵死/JSON错误），或该引擎尝试修复自身问题未果时，
                // 自动按 Codex -> Claude Code -> Antigravity CLI 顺位切换到下一可用引擎继续排障
                let should_failover = engine_errored || fault.component == active.engine;
                if should_failover && engine_idx + 1 < engines.len() {
                    let next = &engines[engine_idx + 1];
                    log.write_stage(
                        "WARN",
                        "doctor.failover",
                        format!(
                            "[AI 自愈切换] {} 本轮未成功（exit={:?}），切换至下一顺位引擎 {} 继续排障",
                            active.engine.title(),
                            exit_code,
                            next.engine.title()
                        ),
                        Some(api_key),
                    );
                    engine_idx += 1;
                } else if fatal_auth {
                    let msg = format!(
                        "{} 自愈引擎本身鉴权失败（第 {round} 轮，可能是账号凭证已失效）: {safe_verify_err}",
                        active.engine.title()
                    );
                    log.record_task_summary(
                        DoctorTaskRecord {
                            component: fault.component.as_str().to_owned(),
                            stage: fault.stage.to_owned(),
                            deterministic_error: safe_verify_err,
                            doctor_triggered: true,
                            doctor_engine: Some(active.engine.as_str().to_owned()),
                            engine_source: Some(active.engine_source_tag().to_owned()),
                            trigger_code: None,
                            post_verify_passed: Some(false),
                            doctor_model: Some(active.model.clone()),
                            outcome: "doctor_auth_failed".into(),
                            rounds: round,
                            exit_code,
                            elapsed_ms: total_started.elapsed().as_millis() as u64,
                            summary: msg.clone(),
                        },
                        Some(api_key),
                    );
                    return Err(RepairLoopError::Failed {
                        message: msg.clone(),
                        engine: Some(active.engine),
                        rounds: round,
                        summary: msg,
                        touched_files: all_touched_files,
                    });
                }

                round += 1;
            }
        }
    }

    let final_summary = history
        .iter()
        .map(|h| {
            format!(
                "R{}/{}(exit={:?}): {}",
                h.round,
                h.engine,
                h.exit_code,
                Diagnostics::excerpt(&h.verifier_error, Some(api_key), 180)
            )
        })
        .collect::<Vec<_>>()
        .join(" -> ");
    let last_engine = engines.get(engine_idx.min(engines.len().saturating_sub(1)));
    let last_model = last_engine.map(|e| e.model.clone());
    let last_engine_id = last_engine.map(|e| e.engine.as_str().to_owned());
    let final_err = format!(
        "经 {max_rounds} 轮 AI 自愈仍未通过确定性验证: {}",
        Diagnostics::excerpt(&current_error, Some(api_key), 260)
    );
    log.record_task_summary(
        DoctorTaskRecord {
            component: fault.component.as_str().to_owned(),
            stage: fault.stage.to_owned(),
            deterministic_error: current_error,
            doctor_triggered: true,
            doctor_engine: last_engine_id,
            engine_source: last_engine.map(|e| e.engine_source_tag().to_owned()),
            trigger_code: None,
            post_verify_passed: Some(false),
            doctor_model: last_model,
            outcome: "exhausted".into(),
            rounds: history.len() as u32,
            exit_code: history.last().and_then(|h| h.exit_code),
            elapsed_ms: total_started.elapsed().as_millis() as u64,
            summary: format!("{final_err} | {final_summary}"),
        },
        Some(api_key),
    );
    Err(RepairLoopError::Failed {
        message: final_err.clone(),
        engine: last_engine.map(|e| e.engine),
        rounds: history.len() as u32,
        summary: format!("{final_err} | {final_summary}"),
        touched_files: all_touched_files,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::bundle::{BundleManifest, BundleMode};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    fn make_empty_bundle(dir: &Path) -> OfflineBundle {
        OfflineBundle {
            root: dir.to_path_buf(),
            manifest: BundleManifest {
                schema_version: 1,
                target: "macos-arm64".into(),
                mode: BundleMode::Offline,
                stub: false,
                download_base_url: None,
                components: BTreeMap::new(),
            },
        }
    }

    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_doctor_engines_follows_codex_claude_agy_priority_and_skips_broken_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let bundle = make_empty_bundle(tmp.path());

        let ok_script = "#!/bin/sh\necho '1.0.0'\nexit 0\n";
        let broken_script = "#!/bin/sh\necho 'missing dll' >&2\nexit 1\n";

        // 传入故意打乱顺序的候选列表，验证始终严格遵守 Codex -> Claude -> Agy 顺序
        let candidates = vec![
            DoctorCandidate {
                engine: ComponentId::Agy,
                model: "gemini-2.5-pro".into(),
                candidate_models: vec!["gemini-2.5-pro".into()],
            },
            DoctorCandidate {
                engine: ComponentId::Claude,
                model: "claude-sonnet-4-6".into(),
                candidate_models: vec!["claude-sonnet-4-6".into()],
            },
            DoctorCandidate {
                engine: ComponentId::Codex,
                model: "gpt-5.3-codex".into(),
                candidate_models: vec!["gpt-5.3-codex".into()],
            },
        ];

        // 1. 仅 agy 已安装且可用 -> 选择 Antigravity CLI
        write_exec_script(&bin_dir.join("agy"), ok_script);
        let r1 = resolve_doctor_engines(&bundle, &bin_dir, &candidates, None).await;
        assert_eq!(
            r1.iter().map(|e| e.engine).collect::<Vec<_>>(),
            vec![ComponentId::Agy]
        );
        assert!(r1[0].from_installed);

        // 2. codex 损坏（--version 返回非零），claude 与 agy 正常 -> 跳过 codex，依次为 Claude -> Agy
        write_exec_script(&bin_dir.join("codex"), broken_script);
        write_exec_script(&bin_dir.join("claude"), ok_script);
        let r2 = resolve_doctor_engines(&bundle, &bin_dir, &candidates, None).await;
        assert_eq!(
            r2.iter().map(|e| e.engine).collect::<Vec<_>>(),
            vec![ComponentId::Claude, ComponentId::Agy]
        );

        // 3. 全部 3 个都健康 -> 顺序严格为 Codex -> Claude -> Agy
        write_exec_script(&bin_dir.join("codex"), ok_script);
        let r3 = resolve_doctor_engines(&bundle, &bin_dir, &candidates, None).await;
        assert_eq!(
            r3.iter().map(|e| e.engine).collect::<Vec<_>>(),
            vec![ComponentId::Codex, ComponentId::Claude, ComponentId::Agy]
        );

        // 4. 指定避开正在修复的 Codex 组件自身 -> 直接跳过 Codex，选 Claude -> Agy
        let r4 = resolve_doctor_engines(&bundle, &bin_dir, &candidates, Some(ComponentId::Codex))
            .await;
        assert_eq!(
            r4.iter().map(|e| e.engine).collect::<Vec<_>>(),
            vec![ComponentId::Claude, ComponentId::Agy]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fails_over_from_broken_codex_to_claude_then_antigravity_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let target_marker = tmp.path().join("fixed-by-agy.flag");

        let mock_codex = tmp.path().join("mock-codex");
        write_exec_script(
            &mock_codex,
            "#!/bin/sh\necho 'codex-code-mode-host missing' >&2\nexit 1\n",
        );

        let mock_claude = tmp.path().join("mock-claude");
        write_exec_script(
            &mock_claude,
            r#"#!/bin/sh
set -e
test -n "$CLAUDE_CONFIG_DIR"
test -f "$CLAUDE_CONFIG_DIR/settings.json"
echo "$*" | grep -q -- "--dangerously-skip-permissions"
echo "claude temporary runtime error" >&2
exit 1
"#,
        );

        let mock_agy = tmp.path().join("mock-agy");
        write_exec_script(
            &mock_agy,
            &format!(
                r#"#!/bin/sh
set -e
test -f "$HOME/.gemini/config/config.json"
echo "$*" | grep -q -- "--dangerously-skip-permissions"
python3 -c 'import json; d=json.load(open("fault-context.json")); engines=[a["engine"] for a in d["previousAttempts"]]; assert engines == ["codex", "claude"], engines'
printf "fixed-by-agy" > "{}"
printf '{{"response":"Antigravity fixed root cause","status":"ok"}}\n'
exit 0
"#,
                target_marker.display()
            ),
        );

        let engines = vec![
            ResolvedDoctorEngine {
                engine: ComponentId::Codex,
                binary: mock_codex,
                model: "gpt-5.3-codex".into(),
                candidate_models: vec!["gpt-5.3-codex".into()],
                from_installed: true,
                is_codex_package_archive: false,
            },
            ResolvedDoctorEngine {
                engine: ComponentId::Claude,
                binary: mock_claude,
                model: "claude-sonnet-4-6".into(),
                candidate_models: vec!["claude-sonnet-4-6".into()],
                from_installed: true,
                is_codex_package_archive: false,
            },
            ResolvedDoctorEngine {
                engine: ComponentId::Agy,
                binary: mock_agy,
                model: "gemini-2.5-pro".into(),
                candidate_models: vec!["gemini-2.5-pro".into()],
                from_installed: true,
                is_codex_package_archive: false,
            },
        ];

        let diag = Diagnostics::in_memory();
        let fault = FaultContext {
            component: ComponentId::Codex,
            component_title: "Codex CLI",
            stage: "install_cli",
            goal: "修复 Codex 伴随运行库缺失问题".into(),
            acceptance_criteria: vec!["fixed-by-agy.flag 存在".into()],
            deterministic_error: "codex failed".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: tmp.path().to_path_buf(),
            home_dir: tmp.path().to_path_buf(),
            log_file_path: None,
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: MAX_REPAIR_ROUNDS,
            previous_attempts: Vec::new(),
            skill_markdown: None,
            image_paths: Vec::new(),
            interactive: false,
            outcome_file: REPAIR_OUTCOME_FILE.into(),
            conversation: Vec::new(),
            user_notes: Vec::new(),
            prior_steps_summary: Vec::new(),
            probe_nonce: None,
        };

        let marker_for_verify = target_marker.clone();
        let res = repair_with_ai_loop_using_engines(
            &engines,
            fault,
            "sk-doctor-test-key",
            &diag,
            Vec::new,
            |_, _| {},
            move |round| {
                let marker = marker_for_verify.clone();
                async move {
                    if marker.is_file() {
                        Ok(fs::read_to_string(&marker).unwrap())
                    } else {
                        Err(format!("round-{round}-not-fixed"))
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(res, "fixed-by-agy");
        let last = diag.last_task().unwrap();
        assert_eq!(last.outcome, "healed");
        assert_eq!(last.doctor_model.as_deref(), Some("gemini-2.5-pro"));
        assert!(last.summary.contains("Antigravity CLI"));
        assert!(last.summary.contains("Antigravity fixed root cause"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_round_repair_passes_progress_logs_and_previous_attempts_until_verified() {
        let tmp = tempfile::tempdir().unwrap();
        let target_marker = tmp.path().join("fixed.flag");
        let log_file = tmp.path().join("setup.log");
        fs::write(&log_file, "initial setup log line\n").unwrap();

        // 构造一个模拟 codex 可执行脚本：
        // - 第 1 轮校验 fault-context.json 含有 goal/acceptanceCriteria/logFilePath/installProgress 且 recent-install.log 存在，但故意不创建 fixed.flag；
        // - 第 2 轮校验 previousAttempts.len() == 1 且包含第 1 轮 verifierError，然后真正创建 fixed.flag。
        let mock_codex = tmp.path().join("mock-codex");
        write_exec_script(
            &mock_codex,
            &format!(
                r#"#!/bin/sh
set -e
out_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--output-last-message" ]; then
    shift
    out_file="$1"
  fi
  shift
done
test -f fault-context.json
test -f recent-install.log
round=$(python3 -c 'import json; d=json.load(open("fault-context.json")); assert d["goal"]; assert len(d["acceptanceCriteria"]) >= 1; assert d["logFilePath"]; assert len(d["installProgress"]) == 1; print(d["round"])')
if [ "$round" = "1" ]; then
  if [ -n "$out_file" ]; then printf "Round 1 inspected logs, need another pass" > "$out_file"; fi
  exit 0
fi
python3 -c 'import json; d=json.load(open("fault-context.json")); assert len(d["previousAttempts"]) == 1; assert d["previousAttempts"][0]["engine"] == "codex"; assert "round-1-still-broken" in d["previousAttempts"][0]["verifierError"]'
printf "fixed-in-round-2" > "{}"
if [ -n "$out_file" ]; then printf "Round 2 fixed root cause" > "$out_file"; fi
exit 0
"#,
                target_marker.display()
            ),
        );

        let diag = Diagnostics::in_memory();
        diag.record("mock install log entry", None);

        let fault = FaultContext {
            component: ComponentId::Agy,
            component_title: "Antigravity CLI",
            stage: "verify_probe",
            goal: "使 Antigravity CLI 通过连通性验证".into(),
            acceptance_criteria: vec!["fixed.flag 落盘且内容正确".into()],
            deterministic_error: "initial deterministic failure".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: tmp.path().to_path_buf(),
            home_dir: tmp.path().to_path_buf(),
            log_file_path: Some(log_file),
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: MAX_REPAIR_ROUNDS,
            previous_attempts: Vec::new(),
            skill_markdown: None,
            image_paths: Vec::new(),
            interactive: false,
            outcome_file: REPAIR_OUTCOME_FILE.into(),
            conversation: Vec::new(),
            user_notes: Vec::new(),
            prior_steps_summary: Vec::new(),
            probe_nonce: None,
        };

        let rounds_seen = Arc::new(AtomicU32::new(0));
        let rounds_seen_cb = Arc::clone(&rounds_seen);
        let marker_for_verify = target_marker.clone();

        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: mock_codex,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];

        let result = repair_with_ai_loop_using_engines(
            &engines,
            fault,
            "sk-doctor-test-key",
            &diag,
            || {
                vec![ComponentProgressBrief {
                    id: "agy".into(),
                    title: "Antigravity CLI".into(),
                    status: "healing".into(),
                    version: Some("1.5.23".into()),
                    selected_model: Some("gemini-4-carbon".into()),
                    install_path: None,
                    detail: "修复中".into(),
                }]
            },
            move |r, _| {
                rounds_seen_cb.store(r, Ordering::SeqCst);
            },
            move |round| {
                let marker = marker_for_verify.clone();
                async move {
                    if marker.is_file() {
                        Ok(fs::read_to_string(&marker).unwrap())
                    } else {
                        Err(format!("round-{round}-still-broken"))
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(result, "fixed-in-round-2");
        assert_eq!(rounds_seen.load(Ordering::SeqCst), 2);
        let last = diag.last_task().unwrap();
        assert_eq!(last.outcome, "healed");
        assert!(last.summary.contains("第 2/3 轮"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_after_max_rounds_when_verifier_never_passes() {
        let tmp = tempfile::tempdir().unwrap();
        let mock_codex = tmp.path().join("mock-codex-fail");
        write_exec_script(&mock_codex, "#!/bin/sh\necho tried\nexit 0\n");

        let diag = Diagnostics::in_memory();
        let fault = FaultContext {
            component: ComponentId::Codex,
            component_title: "Codex CLI",
            stage: "install_cli",
            goal: "完成 Codex 安装".into(),
            acceptance_criteria: vec!["codex --version 通过".into()],
            deterministic_error: "disk full".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: tmp.path().to_path_buf(),
            home_dir: tmp.path().to_path_buf(),
            log_file_path: None,
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: 3,
            previous_attempts: Vec::new(),
            skill_markdown: None,
            image_paths: Vec::new(),
            interactive: false,
            outcome_file: REPAIR_OUTCOME_FILE.into(),
            conversation: Vec::new(),
            user_notes: Vec::new(),
            prior_steps_summary: Vec::new(),
            probe_nonce: None,
        };

        let verify_calls = Arc::new(AtomicU32::new(0));
        let vc = Arc::clone(&verify_calls);
        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: mock_codex,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];

        let err = repair_with_ai_loop_using_engines(
            &engines,
            fault,
            "sk-test",
            &diag,
            Vec::new,
            |_, _| {},
            move |round| {
                let vc = Arc::clone(&vc);
                async move {
                    vc.fetch_add(1, Ordering::SeqCst);
                    Err::<(), String>(format!("still failing on round {round}"))
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(verify_calls.load(Ordering::SeqCst), 3);
        assert!(err.contains("经 3 轮 AI 自愈"));
        assert_eq!(diag.last_task().unwrap().outcome, "exhausted");
    }

    #[test]
    fn embeds_probe_nonce_in_prompt_without_serializing_to_fault_context_json() {
        let fault = FaultContext {
            component: ComponentId::Claude,
            component_title: "Claude Code",
            stage: "verify_probe",
            goal: "修复连接配置".into(),
            acceptance_criteria: vec!["探针通过".into()],
            deterministic_error: "HTTP 400".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: PathBuf::from("/tmp/bin"),
            home_dir: PathBuf::from("/tmp/home"),
            log_file_path: None,
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: 3,
            previous_attempts: Vec::new(),
            skill_markdown: None,
            image_paths: Vec::new(),
            interactive: false,
            outcome_file: REPAIR_OUTCOME_FILE.into(),
            conversation: Vec::new(),
            user_notes: Vec::new(),
            prior_steps_summary: Vec::new(),
            probe_nonce: Some("tmprobe-abc12345".into()),
        };

        let prompt = build_round_prompt(&fault, ComponentId::Codex);
        assert!(prompt.contains("tmprobe-abc12345"));
        assert!(prompt.contains("无人值守模式"));
        assert!(prompt.contains("严禁输出 `need_user`"));

        let serialized = serde_json::to_string(&fault).unwrap();
        assert!(!serialized.contains("tmprobe-abc12345"));
    }

    #[test]
    fn parses_repair_outcome_three_states_fences_redaction_and_fallbacks() {
        let fixed = parse_repair_outcome(
            r#"```json
{"status":"FIXED","summary":"已清理 ANTHROPIC_MODEL，密钥 sk-super-secret-12345 已脱敏","touchedFiles":["~/.claude/settings.json","~/.claude/settings.json"]}
```"#,
            Some("sk-super-secret-12345"),
        )
        .unwrap();
        assert_eq!(fixed.status, RepairOutcomeStatus::Fixed);
        assert!(!fixed.summary.contains("sk-super-secret-12345"));
        assert_eq!(fixed.touched_files, vec!["~/.claude/settings.json"]);

        let ask = parse_repair_outcome(
            r#"{"status":"need_user","summary":"发现旧版冲突","question":"是否卸载旧版？","options":[{"label":"仅优先新版","recommended":true},{"id":"rm","label":"卸载旧版","danger":true},{"label":"保留"},{"label":"忽略"},{"label":"超出第5项应被截断"}]}"#,
            None,
        )
        .unwrap();
        assert_eq!(ask.status, RepairOutcomeStatus::NeedUser);
        assert_eq!(ask.question.as_deref(), Some("是否卸载旧版？"));
        assert_eq!(ask.options.len(), 4);
        assert_eq!(ask.options[0].id, "opt-1");
        assert!(ask.options[0].recommended);
        assert!(ask.options[1].danger);
        assert!(ask.allow_free_text);

        let unfixable = parse_repair_outcome(
            r#"{"status":"unfixable","summary":"账号已被禁用"}"#,
            None,
        )
        .unwrap();
        assert_eq!(unfixable.status, RepairOutcomeStatus::Unfixable);

        assert!(parse_repair_outcome("not json at all", None).is_none());
        assert!(parse_repair_outcome(r#"{"status":"unknown"}"#, None).is_none());
    }

    #[test]
    fn parses_codex_claude_agy_stream_events_and_redacts_secrets() {
        let home = PathBuf::from("/Users/tester");
        let secret = "sk-live-secret-token-987654";

        // 1. Codex JSONL: command_execution + file_change + agent_message
        let mut codex_state = StreamParseState::default();
        let o1 = parse_stream_line(
            ComponentId::Codex,
            r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"which codex"}}"#,
            &home,
            Some(secret),
            &mut codex_state,
        );
        assert_eq!(o1.steps.len(), 1);
        assert_eq!(o1.steps[0].0, RepairStepKind::Read);

        // 同一 item.id 的 completed 不重复发射步骤
        let o1_dup = parse_stream_line(
            ComponentId::Codex,
            r#"{"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"which codex"}}"#,
            &home,
            Some(secret),
            &mut codex_state,
        );
        assert!(o1_dup.steps.is_empty());

        let o2 = parse_stream_line(
            ComponentId::Codex,
            r#"{"type":"item.completed","item":{"id":"f1","type":"file_change","changes":[{"path":"/Users/tester/.claude/settings.json","kind":"update"},{"path":"repair-outcome.json","kind":"create"}]}}"#,
            &home,
            Some(secret),
            &mut codex_state,
        );
        assert_eq!(o2.new_touched_files, vec!["~/.claude/settings.json"]);
        assert_eq!(o2.steps[0].0, RepairStepKind::Write);

        // 2. Claude stream-json: Edit + Bash + result + secret redaction
        let mut claude_state = StreamParseState::default();
        let c1 = parse_stream_line(
            ComponentId::Claude,
            &format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Edit","input":{{"file_path":"/Users/tester/.codex/config.toml"}}}},{{"type":"tool_use","id":"t2","name":"Bash","input":{{"command":"curl -H 'Authorization: Bearer {secret}' https://example.com > /tmp/out"}}}}]}}}}"#
            ),
            &home,
            Some(secret),
            &mut claude_state,
        );
        assert_eq!(c1.new_touched_files, vec!["~/.codex/config.toml"]);
        assert_eq!(c1.steps.len(), 2);
        assert_eq!(c1.steps[1].0, RepairStepKind::Write);
        assert!(!c1.steps[1].1.contains(secret));

        // 3. Agy stream-json: tool_use + result
        let mut agy_state = StreamParseState::default();
        let a1 = parse_stream_line(
            ComponentId::Agy,
            r#"{"type":"tool_use","tool_name":"read_file","parameters":{"path":"/Users/tester/.gemini/config/config.json"}}"#,
            &home,
            Some(secret),
            &mut agy_state,
        );
        assert_eq!(a1.steps.len(), 1);
        assert_eq!(a1.steps[0].0, RepairStepKind::Read);
        assert!(a1.steps[0].1.contains("~/.gemini/config/config.json"));

        let _ = parse_stream_line(
            ComponentId::Agy,
            r#"{"type":"result","status":"ok","response":"done"}"#,
            &home,
            Some(secret),
            &mut agy_state,
        );
        assert_eq!(agy_state.last_agent_message.as_deref(), Some("done"));
        assert!(!agy_state.json_error);
    }

    fn make_base_fault(tmp: &Path, interactive: bool) -> FaultContext {
        FaultContext {
            component: ComponentId::Claude,
            component_title: "Claude Code",
            stage: "manual_ai_repair",
            goal: "修复 Claude Code 配置".into(),
            acceptance_criteria: vec!["marker 存在".into()],
            deterministic_error: "initial error".into(),
            offline_artifact_path: None,
            expected_sha256: None,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            managed_bin_dir: tmp.to_path_buf(),
            home_dir: tmp.to_path_buf(),
            log_file_path: None,
            recent_log_file: "recent-install.log".into(),
            install_progress: Vec::new(),
            round: 1,
            max_rounds: 3,
            previous_attempts: Vec::new(),
            skill_markdown: None,
            image_paths: Vec::new(),
            interactive,
            outcome_file: REPAIR_OUTCOME_FILE.into(),
            conversation: Vec::new(),
            user_notes: Vec::new(),
            prior_steps_summary: Vec::new(),
            probe_nonce: None,
        }
    }

    #[tokio::test]
    async fn idle_watchdog_keeps_alive_on_heartbeats_and_kills_stalled_process() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("heartbeat-ok.flag");

        // 进程总时长 ~700ms，但每 120ms 打印一次心跳，远小于 350ms idle 阈值 -> 应存活并成功
        let heartbeat_script = tmp.path().join("mock-heartbeat");
        write_exec_script(
            &heartbeat_script,
            &format!(
                r#"#!/bin/sh
for i in 1 2 3 4 5; do
  printf '{{"type":"item.started","item":{{"id":"h%s","type":"command_execution","command":"which claude"}}}}\n' "$i"
  sleep 0.12
done
printf "ok" > "{}"
printf '{{"status":"fixed","summary":"heartbeat completed"}}' > repair-outcome.json
exit 0
"#,
                marker.display()
            ),
        );

        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: heartbeat_script,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let diag = Diagnostics::in_memory();
        let (_tx, mut rx) = watch::channel(RepairControlState::default());
        let marker_v = marker.clone();
        let mut step_count = 0usize;

        let res = repair_with_ai_session(
            &engines,
            make_base_fault(tmp.path(), true),
            "sk-test",
            &diag,
            WatchdogConfig {
                idle_stall_timeout: Duration::from_millis(450),
                hard_safety_cap: Duration::from_secs(10),
                ..WatchdogConfig::default()
            },
            &mut rx,
            Vec::new,
            |ev| {
                if matches!(ev, DoctorEvent::Step { .. }) {
                    step_count += 1;
                }
            },
            Vec::new,
            |_| async { Err(UserWaitAbort::Cancelled) },
            move |_| {
                let m = marker_v.clone();
                async move {
                    if m.is_file() {
                        Ok("verified".to_owned())
                    } else {
                        Err("missing".to_owned())
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(res.value, "verified");
        assert!(step_count >= 5);

        // 真正卡死无输出的进程 -> 应在 ~250ms 被空闲看门狗终止
        let stalled_script = tmp.path().join("mock-stalled");
        write_exec_script(&stalled_script, "#!/bin/sh\nsleep 30\n");
        let stalled_engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: stalled_script,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let mut fault_stall = make_base_fault(tmp.path(), false);
        fault_stall.max_rounds = 1;
        let started = Instant::now();
        let (_tx2, mut rx2) = watch::channel(RepairControlState::default());
        let err = repair_with_ai_session(
            &stalled_engines,
            fault_stall,
            "sk-test",
            &diag,
            WatchdogConfig {
                idle_stall_timeout: Duration::from_millis(250),
                hard_safety_cap: Duration::from_secs(5),
                ..WatchdogConfig::default()
            },
            &mut rx2,
            Vec::new,
            |_| {},
            Vec::new,
            |_| async { Err(UserWaitAbort::Cancelled) },
            |_| async { Err::<(), String>("still broken".into()) },
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(matches!(err, RepairLoopError::Failed { .. }));
    }

    #[tokio::test]
    async fn interactive_need_user_resumes_without_consuming_round_and_non_interactive_rejects_it() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("answered.flag");

        // 首次看到 conversation 为空时写 need_user；第二次看到用户答复后写 marker 和 fixed
        let ask_script = tmp.path().join("mock-ask");
        write_exec_script(
            &ask_script,
            &format!(
                r#"#!/bin/sh
set -e
turns=$(python3 -c 'import json; d=json.load(open("fault-context.json")); print(len(d.get("conversation", [])))')
if [ "$turns" = "0" ]; then
  printf '{{"status":"need_user","summary":"发现旧版","question":"如何处理旧版？","options":[{{"id":"keep","label":"保留旧版","recommended":true}}]}}' > repair-outcome.json
  exit 0
fi
python3 -c 'import json; d=json.load(open("fault-context.json")); assert "保留旧版" in d["conversation"][0]["userReply"]'
printf "fixed" > "{}"
printf '{{"status":"fixed","summary":"已按用户偏好修复","touchedFiles":["~/.claude/settings.json"]}}' > repair-outcome.json
exit 0
"#,
                marker.display()
            ),
        );

        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: ask_script.clone(),
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let diag = Diagnostics::in_memory();
        let (_tx, mut rx) = watch::channel(RepairControlState::default());
        let asked = Arc::new(AtomicU32::new(0));
        let asked_c = Arc::clone(&asked);
        let marker_v = marker.clone();

        let mut fault = make_base_fault(tmp.path(), true);
        fault.max_rounds = 1; // 仅 1 轮配额，验证 need_user 绝不消耗失败轮次

        let outcome = repair_with_ai_session(
            &engines,
            fault,
            "sk-test",
            &diag,
            WatchdogConfig::default(),
            &mut rx,
            Vec::new,
            |_| {},
            Vec::new,
            move |q| {
                let asked_c = Arc::clone(&asked_c);
                async move {
                    asked_c.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(q.question, "如何处理旧版？");
                    Ok(UserReplyPayload {
                        reply_text: "保留旧版".into(),
                        image_paths: Vec::new(),
                    })
                }
            },
            move |_| {
                let m = marker_v.clone();
                async move {
                    if m.is_file() {
                        Ok("ok".to_owned())
                    } else {
                        Err("not yet".to_owned())
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.rounds, 1);
        assert!(outcome
            .touched_files
            .contains(&"~/.claude/settings.json".to_owned()));

        // 非交互模式：同样输出 need_user 的脚本绝不触发 wait_for_user_reply
        let _ = fs::remove_file(&marker);
        let asked_non_interactive = Arc::new(AtomicU32::new(0));
        let asked_ni_c = Arc::clone(&asked_non_interactive);
        let (_tx2, mut rx2) = watch::channel(RepairControlState::default());
        let mut fault_ni = make_base_fault(tmp.path(), false);
        fault_ni.max_rounds = 1;

        let err = repair_with_ai_session(
            &engines,
            fault_ni,
            "sk-test",
            &diag,
            WatchdogConfig::default(),
            &mut rx2,
            Vec::new,
            |_| {},
            Vec::new,
            move |_| {
                let c = Arc::clone(&asked_ni_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(UserReplyPayload {
                        reply_text: "should-not-run".into(),
                        image_paths: Vec::new(),
                    })
                }
            },
            |_| async { Err::<String, String>("not fixed".into()) },
        )
        .await
        .unwrap_err();
        assert_eq!(asked_non_interactive.load(Ordering::SeqCst), 0);
        assert!(matches!(err, RepairLoopError::Failed { .. }));
    }

    #[tokio::test]
    async fn reorient_carries_user_notes_without_consuming_round_and_cancel_aborts_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("reoriented.flag");

        // 首次调用没有 userNotes 时先发一行心跳然后长时间等待；收到 Reorient 后重新启动看到 userNotes 立即修复完成
        let reorient_script = tmp.path().join("mock-reorient");
        write_exec_script(
            &reorient_script,
            &format!(
                r#"#!/bin/sh
set -e
notes=$(python3 -c 'import json; d=json.load(open("fault-context.json")); print(len(d.get("userNotes", [])))')
if [ "$notes" = "0" ]; then
  printf '{{"type":"item.started","item":{{"id":"r1","type":"command_execution","command":"which claude"}}}}\n'
  sleep 20
  exit 0
fi
python3 -c 'import json; d=json.load(open("fault-context.json")); assert "公司代理7890" in d["userNotes"][0]["text"]'
printf "done" > "{}"
printf '{{"status":"fixed","summary":"已结合新线索修复"}}' > repair-outcome.json
exit 0
"#,
                marker.display()
            ),
        );

        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: reorient_script,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let diag = Diagnostics::in_memory();
        let (tx, mut rx) = watch::channel(RepairControlState::default());
        let pending_notes = Arc::new(std::sync::Mutex::new(Vec::<RepairUserNote>::new()));
        let notes_for_drain = Arc::clone(&pending_notes);
        let notes_for_trigger = Arc::clone(&pending_notes);
        let tx_trigger = tx.clone();
        let triggered = Arc::new(AtomicU32::new(0));
        let triggered_c = Arc::clone(&triggered);
        let marker_v = marker.clone();

        let mut fault = make_base_fault(tmp.path(), true);
        fault.max_rounds = 1; // 验证 Reorient 不扣失败轮次

        let outcome = repair_with_ai_session(
            &engines,
            fault,
            "sk-test",
            &diag,
            WatchdogConfig::default(),
            &mut rx,
            Vec::new,
            move |ev| {
                if matches!(ev, DoctorEvent::Step { .. })
                    && triggered_c.fetch_add(1, Ordering::SeqCst) == 0
                {
                    notes_for_trigger.lock().unwrap().push(RepairUserNote {
                        text: "我开了公司代理7890".into(),
                        image_paths: Vec::new(),
                        at: 1,
                    });
                    let _ = tx_trigger.send(RepairControlState {
                        cancel: false,
                        reorient_gen: 1,
                    });
                }
            },
            move || std::mem::take(&mut *notes_for_drain.lock().unwrap()),
            |_| async { Err(UserWaitAbort::Cancelled) },
            move |_| {
                let m = marker_v.clone();
                async move {
                    if m.is_file() {
                        Ok("reoriented-ok".to_owned())
                    } else {
                        Err("missing".to_owned())
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(outcome.value, "reoriented-ok");
        assert_eq!(outcome.rounds, 1);

        // Cancel 应立刻终止正在运行的进程
        let slow_script = tmp.path().join("mock-cancel");
        write_exec_script(&slow_script, "#!/bin/sh\nsleep 30\n");
        let slow_engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: slow_script,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let (tx_c, mut rx_c) = watch::channel(RepairControlState::default());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = tx_c.send(RepairControlState {
                cancel: true,
                reorient_gen: 0,
            });
        });
        let started = Instant::now();
        let err = repair_with_ai_session(
            &slow_engines,
            make_base_fault(tmp.path(), true),
            "sk-test",
            &diag,
            WatchdogConfig::default(),
            &mut rx_c,
            Vec::new,
            |_| {},
            Vec::new,
            |_| async { Err(UserWaitAbort::Cancelled) },
            |_| async { Err::<(), String>("nope".into()) },
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(matches!(err, RepairLoopError::Cancelled));
    }

    #[tokio::test]
    async fn unfixable_checks_verifier_once_then_stops_early_without_wasting_rounds() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock-unfixable");
        write_exec_script(
            &script,
            r#"#!/bin/sh
printf '{"status":"unfixable","summary":"账号已被停用，请先联系管理员恢复"}' > repair-outcome.json
exit 0
"#,
        );
        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: script,
            model: "gpt-5.3-codex".into(),
            candidate_models: vec!["gpt-5.3-codex".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let diag = Diagnostics::in_memory();
        let (_tx, mut rx) = watch::channel(RepairControlState::default());
        let verify_calls = Arc::new(AtomicU32::new(0));
        let vc = Arc::clone(&verify_calls);

        let err = repair_with_ai_session(
            &engines,
            make_base_fault(tmp.path(), true),
            "sk-test",
            &diag,
            WatchdogConfig::default(),
            &mut rx,
            Vec::new,
            |_| {},
            Vec::new,
            |_| async { Err(UserWaitAbort::Cancelled) },
            move |_| {
                let vc = Arc::clone(&vc);
                async move {
                    vc.fetch_add(1, Ordering::SeqCst);
                    Err::<(), String>("auth 403".into())
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(verify_calls.load(Ordering::SeqCst), 1);
        match err {
            RepairLoopError::Failed {
                message, rounds, ..
            } => {
                assert_eq!(rounds, 1);
                assert!(message.contains("账号已被停用"));
            }
            _ => panic!("expected Failed"),
        }
        assert_eq!(diag.last_task().unwrap().outcome, "unfixable");
    }

    #[test]
    fn unattended_watchdog_and_codex_sandbox_probe_header_constraints_hold() {
        let wd = WatchdogConfig::unattended();
        assert_eq!(wd.idle_stall_timeout, Duration::from_secs(120));
        assert_eq!(wd.hard_safety_cap, Duration::from_secs(300));

        let toml = ccswitch::build_codex_config_toml_for_sandbox(
            "sk-tm-doc",
            "gpt-6.2-sol",
            &["gpt-6.2-sol".into()],
            "https://token-matrix.com/v1",
            Some("tmprobe-sandbox-123"),
        )
        .unwrap();
        assert!(toml.contains("X-TM-Install-Probe"));
        assert!(toml.contains("tmprobe-sandbox-123"));
        assert!(toml.contains("supports_websockets = false"));
        assert!(toml.contains("model_reasoning_effort = \"medium\""));
        assert!(toml.contains("web_search = \"disabled\""));
        assert!(toml.contains("image_generation = false"));

        // Manual AI repair (no probe nonce) must not inject X-TM-Install-Probe or force supports_websockets
        let manual_toml = ccswitch::build_codex_config_toml_for_sandbox(
            "sk-tm-doc",
            "gpt-6.2-sol",
            &["gpt-6.2-sol".into()],
            "https://token-matrix.com/v1",
            None,
        )
        .unwrap();
        assert!(!manual_toml.contains("X-TM-Install-Probe"));
        assert!(!manual_toml.contains("supports_websockets"));

        let tmp = tempfile::tempdir().unwrap();
        let prompt = build_round_prompt(&make_base_fault(tmp.path(), false), ComponentId::Codex);
        assert!(prompt.contains("X-TM-Install-Probe"));
        assert!(prompt.contains("agent executor error"));

        let mut codex_fault = make_base_fault(tmp.path(), true);
        codex_fault.component = ComponentId::Codex;
        let codex_prompt = build_round_prompt(&codex_fault, ComponentId::Claude);
        assert!(codex_prompt.contains("x-openai-actor-authorization"));
        assert!(codex_prompt.contains("image_generation = true"));
        assert!(codex_prompt.contains("严禁设置全局 `OPENAI_API_KEY`"));
        assert!(codex_prompt.contains(".system/imagegen"));
    }

    #[test]
    fn codex_image_command_separates_prompt_with_double_dash_and_agy_disables_autoupdate() {
        let tmp = tempfile::tempdir().unwrap();
        let img = tmp.path().join("shot.png");
        fs::write(&img, b"fake-png").unwrap();

        let mut fault = make_base_fault(tmp.path(), true);
        fault.image_paths = vec![img.clone()];

        let codex_eng = ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: tmp.path().join("codex"),
            model: "gpt-6.3-astra".into(),
            candidate_models: vec!["gpt-6.3-astra".into()],
            from_installed: true,
            is_codex_package_archive: false,
        };
        let codex_cmd = build_engine_command(
            &codex_eng,
            tmp.path(),
            &fault,
            "sk-tm-test",
            "FIX_PROMPT_PAYLOAD",
            &tmp.path().join("summary.txt"),
        )
        .unwrap();
        let args: Vec<String> = codex_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let img_pos = args.iter().position(|a| a == "--image").expect("missing --image");
        let sep_pos = args.iter().position(|a| a == "--").expect("missing -- separator before prompt");
        let prompt_pos = args
            .iter()
            .position(|a| a == "FIX_PROMPT_PAYLOAD")
            .expect("missing prompt");
        assert!(
            img_pos < sep_pos && sep_pos + 1 == prompt_pos,
            "Codex `--image <FILE>...` 后必须紧跟 `--` 再接 prompt，实际参数: {args:?}"
        );

        let agy_eng = ResolvedDoctorEngine {
            engine: ComponentId::Agy,
            binary: tmp.path().join("agy"),
            model: "gemini-4-carbon".into(),
            candidate_models: vec!["gemini-4-carbon".into()],
            from_installed: true,
            is_codex_package_archive: false,
        };
        let agy_cmd = build_engine_command(
            &agy_eng,
            tmp.path(),
            &fault,
            "sk-tm-test",
            "FIX_PROMPT_PAYLOAD",
            &tmp.path().join("summary.txt"),
        )
        .unwrap();
        let agy_env_val = agy_cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "AGY_CLI_DISABLE_AUTO_UPDATE")
            .and_then(|(_, v)| v.map(|s| s.to_string_lossy().into_owned()));
        assert_eq!(
            agy_env_val.as_deref(),
            Some("true"),
            "Antigravity CLI 自更新禁用变量必须严格为 \"true\""
        );
        let agy_args: Vec<String> = agy_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            agy_args.windows(2).any(|w| w[0] == "--print-timeout" && w[1] == "180"),
            "Antigravity 自愈命令应携带 --print-timeout 180 双保险，实际: {agy_args:?}"
        );
    }

    #[test]
    fn parses_terminal_and_active_work_signals_across_all_three_engines() {
        let home = Path::new("/Users/tester");
        let mut st = StreamParseState::default();

        let codex_start = parse_stream_line(
            ComponentId::Codex,
            r#"{"type":"item.started","item":{"id":"1","type":"command_execution","command":"ls"}}"#,
            home,
            None,
            &mut st,
        );
        assert!(codex_start.active_work_event);
        assert!(!codex_start.terminal_signal);

        let codex_done = parse_stream_line(
            ComponentId::Codex,
            r#"{"type":"turn.completed","usage":{"input_tokens":10}}"#,
            home,
            None,
            &mut st,
        );
        assert!(codex_done.terminal_signal);

        let claude_done = parse_stream_line(
            ComponentId::Claude,
            r#"{"type":"result","is_error":false,"result":"fixed"}"#,
            home,
            None,
            &mut st,
        );
        assert!(claude_done.terminal_signal);

        let agy_done = parse_stream_line(
            ComponentId::Agy,
            r#"{"type":"result","status":"ok","response":"done"}"#,
            home,
            None,
            &mut st,
        );
        assert!(agy_done.terminal_signal);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_idle_grace_reaps_hanging_process_despite_stderr_noise_without_hitting_hard_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("fixed.marker");
        let script = tmp.path().join("mock-terminal-hang");
        // 模拟 CLI 写好修复标记、输出 repair-outcome.json 与 turn.completed 后，
        // 因孙进程滞留不退出且每 50ms 向 stderr 狂刷噪音：必须在 ~300ms 宽限期收割并正常验收，绝不卡满 20s hard cap
        write_exec_script(
            &script,
            &format!(
                r#"#!/bin/sh
touch "{marker}"
printf '{{"status":"fixed","summary":"done early","touchedFiles":[]}}\n' > repair-outcome.json
printf '{{"type":"turn.completed"}}\n'
i=0
while [ $i -lt 400 ]; do
  printf 'background grandchild stderr noise %d\n' "$i" >&2
  sleep 0.05
  i=$((i + 1))
done
"#,
                marker = marker.display()
            ),
        );

        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: script,
            model: "gpt-6.3-astra".into(),
            candidate_models: vec!["gpt-6.3-astra".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let diag = Diagnostics::in_memory();
        let (_tx, mut rx) = watch::channel(RepairControlState::default());
        let marker_v = marker.clone();
        let started = Instant::now();

        let res = repair_with_ai_session(
            &engines,
            make_base_fault(tmp.path(), false),
            "sk-test",
            &diag,
            WatchdogConfig {
                idle_stall_timeout: Duration::from_secs(10),
                hard_safety_cap: Duration::from_secs(20),
                terminal_grace_idle: Duration::from_millis(300),
                terminal_grace_max: Duration::from_millis(900),
            },
            &mut rx,
            Vec::new,
            |_| {},
            Vec::new,
            |_| async { Err(UserWaitAbort::Cancelled) },
            move |_| {
                let m = marker_v.clone();
                async move {
                    if m.is_file() {
                        Ok("healed-fast".to_owned())
                    } else {
                        Err("missing".to_owned())
                    }
                }
            },
        )
        .await
        .expect("terminal grace should reap cleanly and pass post-verify");

        assert_eq!(res.value, "healed-fast");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "terminal grace must reap promptly instead of burning hard cap, took {:?}",
            started.elapsed()
        );
        let task = diag.last_task().expect("task recorded");
        assert_eq!(task.outcome, "healed");
        assert_eq!(task.exit_code, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repair_loop_stops_immediately_on_subscription_or_wallet_quota_verify_error() {
        let tmp = tempfile::tempdir().unwrap();
        let count_file = tmp.path().join("invocations.log");
        let script = tmp.path().join("mock-quota-stop-cli");
        write_exec_script(
            &script,
            &format!(
                r#"#!/bin/sh
echo "run" >> "{count_file}"
printf '{{"status":"fixed","summary":"tried fixing","touchedFiles":[]}}\n' > repair-outcome.json
printf '{{"type":"turn.completed"}}\n'
exit 0
"#,
                count_file = count_file.display()
            ),
        );

        let engines = vec![ResolvedDoctorEngine {
            engine: ComponentId::Codex,
            binary: script,
            model: "gpt-6.3-astra".into(),
            candidate_models: vec!["gpt-6.3-astra".into()],
            from_installed: true,
            is_codex_package_archive: false,
        }];
        let diag = Diagnostics::in_memory();
        let (_tx, mut rx) = watch::channel(RepairControlState::default());

        let err = repair_with_ai_session(
            &engines,
            make_base_fault(tmp.path(), false),
            "sk-test",
            &diag,
            WatchdogConfig::default(),
            &mut rx,
            Vec::new,
            |_| {},
            Vec::new,
            |_| async { Err(UserWaitAbort::Cancelled) },
            |_| async {
                Err::<String, String>(crate::models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.to_owned())
            },
        )
        .await
        .expect_err("subscription quota limit must fail fast without retrying");

        match err {
            RepairLoopError::Failed {
                message, rounds, ..
            } => {
                assert_eq!(rounds, 1, "must early-stop on round 1 without burning remaining rounds");
                assert_eq!(message, crate::models::SUBSCRIPTION_QUOTA_LIMIT_MESSAGE);
            }
            other => panic!("expected RepairLoopError::Failed, got {other:?}"),
        }

        let runs = std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count();
        assert_eq!(runs, 1, "mock CLI should only be invoked once");
    }
}
