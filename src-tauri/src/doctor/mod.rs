use crate::bundle::{ComponentId, OfflineBundle};
use crate::diagnostics::{Diagnostics, DoctorTaskRecord};
use crate::installer::{ccswitch, cli, verify};
use crate::models;
use serde::Serialize;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;

/// 单次异常最多允许 AI 自愈引擎迭代修复的轮次（绝不一次失败就放弃）。
pub const MAX_REPAIR_ROUNDS: u32 = 3;

/// 多 CLI 兜底自愈引擎固定优先级：Codex CLI -> Claude Code -> Antigravity CLI。
pub const DOCTOR_PRIORITY: [ComponentId; 3] = [
    ComponentId::Codex,
    ComponentId::Claude,
    ComponentId::Agy,
];

const ROUND_TIMEOUT: Duration = Duration::from_secs(120);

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

fn build_engine_command(
    engine: &ResolvedDoctorEngine,
    sandbox_root: &Path,
    fault: &FaultContext,
    api_key: &str,
    prompt: &str,
    summary_file: &Path,
) -> Result<Command, String> {
    let mut cmd = match engine.engine {
        ComponentId::Codex => {
            let (doctor_bin, codex_home) = prepare_codex_sandbox(engine, sandbox_root, api_key)?;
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
                    "--skip-git-repo-check",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "-c",
                    "cli_auth_credentials_store=\"file\"",
                    "--output-last-message",
                ])
                .arg(summary_file);
            for img in &fault.image_paths {
                if img.is_file() {
                    c.arg("--image").arg(img);
                }
            }
            c.arg(prompt);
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
                .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
                .args([
                    "-p",
                    prompt,
                    "--output-format",
                    "text",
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
            for img in &fault.image_paths {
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
            c.env("HOME", &agy_home)
                .env("USERPROFILE", &agy_home)
                .env("GEMINI_CLI_TRUST_WORKSPACE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
                .args([
                    "-p",
                    prompt,
                    "--output-format",
                    "json",
                    "--dangerously-skip-permissions",
                    "--disable-slash-commands",
                    "--print-timeout",
                    "110s",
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
            for img in &fault.image_paths {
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
        .stdin(std::process::Stdio::null())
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

    let image_clause = if !fault.image_paths.is_empty() {
        let paths = fault
            .image_paths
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

    let probe_tag = fault
        .probe_nonce
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| format!("（安装诊断会话标识：`{n}`）"))
        .unwrap_or_default();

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
         {}{}{}{}{}{}\
         \n\
         【严格约束】\n\
         1. 直接在本机实际排查并动手修复根因（例如清理残留进程锁、修复目录/文件权限、修复损坏配置冲突、排除异常代理/环境变量/第三方 MCP 干扰、或使用本地制品完成部署）；\n\
         2. 严禁修改、读取或输出任何 API Key / Token / 密码明文；\n\
         3. 严禁通过写假文件、空脚本或跳过检查来伪造成功，你的改动退出后会立即由独立的确定性验证器真实验收；\n\
         4. 完成后简明输出你定位到的根因与已执行的修复步骤，然后退出。",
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
        retry_clause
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
    on_round_start: R,
    mut verify_fn: F,
) -> Result<(T, ComponentId, u32), String>
where
    P: Fn() -> Vec<ComponentProgressBrief>,
    R: Fn(u32, u32, ComponentId),
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    if engines.is_empty() {
        return Err("未提供可用的 AI 自愈引擎".into());
    }

    let sandbox = tempfile::Builder::new()
        .prefix("tm-ai-doctor-")
        .tempdir()
        .map_err(|e| format!("创建 AI 隔离排障沙箱失败: {e}"))?;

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

    let mut current_error = Diagnostics::redact(&fault.deterministic_error, Some(api_key));
    let mut history: Vec<RepairAttemptRecord> = Vec::new();
    let total_started = Instant::now();
    let mut engine_idx = 0usize;
    let mut round = 1u32;

    while round <= max_rounds && engine_idx < engines.len() {
        let active = &engines[engine_idx];
        on_round_start(round, max_rounds, active.engine);

        fault.round = round;
        fault.deterministic_error = current_error.clone();
        fault.install_progress = progress_provider();
        fault.previous_attempts = history.clone();

        let recent_logs = log.report_logs(Some(api_key));
        let _ = fs::write(sandbox.path().join("recent-install.log"), recent_logs);

        let fault_json_path = sandbox.path().join("fault-context.json");
        fs::write(
            &fault_json_path,
            serde_json::to_vec_pretty(&fault).unwrap_or_default(),
        )
        .map_err(|e| format!("写入故障上下文失败: {e}"))?;

        let prompt = build_round_prompt(&fault, active.engine);
        let summary_file = sandbox
            .path()
            .join(format!("round-{round}-{}-summary.txt", active.engine.as_str()));

        log.write_stage(
            "WARN",
            "doctor.trigger",
            format!(
                "[{} 自愈 第 {round}/{max_rounds} 轮] 组件={} 阶段={} 模型={} 来源={} 当前异常={}",
                active.engine.title(),
                fault.component_title,
                fault.stage,
                active.model,
                if active.from_installed {
                    "已安装CLI"
                } else {
                    "内置制品"
                },
                Diagnostics::excerpt(&current_error, Some(api_key), 240)
            ),
            Some(api_key),
        );

        let round_started = Instant::now();
        let mut cmd = match build_engine_command(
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
                return Err(prep_err);
            }
        };

        let output = tokio::time::timeout(ROUND_TIMEOUT, cmd.output()).await;
        let elapsed_ms = round_started.elapsed().as_millis() as u64;

        let (exit_code, ai_summary, fatal_auth, engine_errored) = match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let (safe_summary, json_error) = extract_engine_summary(
                    active.engine,
                    &summary_file,
                    &stdout,
                    &stderr,
                    api_key,
                );
                let auth_dead = !out.status.success() && is_doctor_auth_fatal(&stderr, &stdout);
                let errored = !out.status.success() || json_error;
                (out.status.code(), safe_summary, auth_dead, errored)
            }
            Ok(Err(e)) => {
                let msg = format!("启动 {} 自愈进程失败: {e}", active.engine.title());
                if engine_idx + 1 < engines.len() {
                    let next = &engines[engine_idx + 1];
                    history.push(RepairAttemptRecord {
                        engine: active.engine.as_str().to_owned(),
                        round,
                        elapsed_ms,
                        exit_code: None,
                        ai_summary: msg.clone(),
                        verifier_error: current_error.clone(),
                    });
                    log.write_stage(
                        "WARN",
                        "doctor.failover",
                        format!(
                            "[AI 自愈切换] {msg}，自动切换至 {}",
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
                        summary: msg.clone(),
                    },
                    Some(api_key),
                );
                return Err(msg);
            }
            Err(_) => (
                None,
                format!("本轮排障超时（>{} 秒）", ROUND_TIMEOUT.as_secs()),
                false,
                true,
            ),
        };

        // 无论 AI 进程退出码如何，均交给独立确定性验证器真实验收（防止误判或漏掉已完成修复）
        match verify_fn(round).await {
            Ok(verified) => {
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
                        summary: format!(
                            "[{}] 第 {round}/{max_rounds} 轮自愈后通过确定性复验 | {}",
                            active.engine.title(),
                            ai_summary
                        ),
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
                return Ok((verified, active.engine, round));
            }
            Err(verify_err) => {
                let safe_verify_err = Diagnostics::redact(&verify_err, Some(api_key));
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

                // 当前引擎执行报错（非零退出/超时/JSON错误），或该引擎尝试修复自身问题未果时，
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
                    return Err(msg);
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
    Err(final_err)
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
            probe_nonce: Some("tmprobe-abc12345".into()),
        };

        let prompt = build_round_prompt(&fault, ComponentId::Codex);
        assert!(prompt.contains("tmprobe-abc12345"));

        let serialized = serde_json::to_string(&fault).unwrap();
        assert!(!serialized.contains("tmprobe-abc12345"));
    }
}
