//! 安装后常驻「AI 修复」模块
//!
//! 职责：
//! 1. 校验并解码用户附带的最多 3 张问题截图（PNG / JPEG / WebP，单张 ≤ 2 MiB）至隔离临时目录；
//! 2. 结合服务端下发的最新排障 SKILL、用户点选的组件/常见现象及补充描述构造定向 `FaultContext`；
//! 3. 按健康 CLI 优先顺序（优先使用故障组件之外的其他健康 CLI，故障组件自身仅作最后兜底）驱动多轮 AI 修复与独立确定性验证；
//! 4. 手动 AI 修复绝不开启一次性安装免用量探针窗口，按常规用量计费以防滥用。

use crate::bundle::{ComponentId, OfflineBundle};
use crate::doctor::{
    self, ComponentProgressBrief, DoctorCandidate, FaultContext, ResolvedDoctorEngine,
    MAX_REPAIR_ROUNDS,
};
use crate::installer::{ccswitch, cli, verify};
use crate::site_config::InstallerRepairConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_REPAIR_IMAGES: usize = 3;
pub const MAX_REPAIR_IMAGE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairImageAttachment {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiRepairRequest {
    pub component: String,
    #[serde(default)]
    pub issue_ids: Vec<String>,
    #[serde(default)]
    pub custom_description: String,
    #[serde(default)]
    pub images: Vec<RepairImageAttachment>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AiRepairPhase {
    #[default]
    Idle,
    Preparing,
    Running,
    WaitingUser,
    Verifying,
    Succeeded,
    Failed,
    Cancelled,
}

impl AiRepairPhase {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Running | Self::WaitingUser | Self::Verifying
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RepairStepKind {
    Read,
    Write,
    Verify,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairStep {
    pub id: u64,
    pub kind: RepairStepKind,
    pub text: String,
    pub detail: Option<String>,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairQuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default)]
    pub danger: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairPendingQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<RepairQuestionOption>,
    pub allow_free_text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairConversationTurn {
    pub question: String,
    pub user_reply: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairUserNote {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_paths: Vec<PathBuf>,
    pub at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairReplyRequest {
    #[serde(default)]
    pub option_id: Option<String>,
    #[serde(default)]
    pub option_label: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub images: Vec<RepairImageAttachment>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairNoteRequest {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub images: Vec<RepairImageAttachment>,
    #[serde(default)]
    pub reorient: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiRepairResult {
    pub ok: bool,
    pub component: String,
    pub engine: Option<String>,
    pub rounds: u32,
    pub elapsed_ms: u64,
    pub summary: String,
    pub error: Option<String>,
    #[serde(default)]
    pub touched_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiRepairState {
    pub running: bool,
    pub phase: AiRepairPhase,
    pub component: Option<String>,
    pub engine: Option<String>,
    pub round: u32,
    pub max_rounds: u32,
    pub started_at: u64,
    pub elapsed_ms: u64,
    pub message: String,
    pub steps: Vec<RepairStep>,
    pub touched_files: Vec<String>,
    pub pending_question: Option<RepairPendingQuestion>,
    pub has_pending_note: bool,
    pub last_result: Option<AiRepairResult>,
}

pub fn normalize_repair_component(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Ok("claude"),
        "codex" => Ok("codex"),
        "agy" | "antigravity" => Ok("agy"),
        "grok" | "grokbuild" | "grok-build" | "grok-cli" => Ok("grok"),
        "orca" => Ok("orca"),
        "ccswitch" | "cc-switch" => Ok("ccswitch"),
        "general" | "" => Ok("general"),
        other => Err(format!("不支持的修复目标组件: {other}")),
    }
}

pub fn repair_component_to_id(component: &str) -> Option<ComponentId> {
    ComponentId::from_wire_id(component)
}

pub fn repair_component_label(component: &str) -> &'static str {
    ComponentId::from_wire_id(component)
        .map(ComponentId::title)
        .unwrap_or("通用环境")
}

fn extension_for_mime(mime: &str) -> Result<&'static str, String> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Ok("png"),
        "image/jpeg" | "image/jpg" => Ok("jpg"),
        "image/webp" => Ok("webp"),
        other => Err(format!(
            "不支持的图片格式 `{other}`，仅支持 PNG / JPEG / WebP"
        )),
    }
}

fn decode_b64_char(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// 纯 Rust 有界 Base64 解码器（自动兼容 data URL 前缀与换行空白，严格限制解码体积）。
pub fn decode_base64_bounded(input: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let trimmed = input.trim();
    let payload = if let Some((_, after_comma)) = trimmed.split_once(";base64,") {
        after_comma
    } else {
        trimmed
    };

    let mut clean: Vec<u8> = Vec::with_capacity(payload.len().min((max_bytes / 3 + 2) * 4));
    for b in payload.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        clean.push(b);
        if clean.len() > (max_bytes / 3 + 2) * 4 {
            return Err(format!(
                "单张截图大小超出上限（最大 {} MiB）",
                max_bytes / (1024 * 1024)
            ));
        }
    }

    if clean.is_empty() {
        return Err("截图内容为空".into());
    }
    if clean.len() % 4 == 1 {
        return Err("截图 Base64 编码长度无效".into());
    }

    let mut out = Vec::with_capacity((clean.len() / 4 + 1) * 3);
    let mut i = 0usize;
    while i < clean.len() {
        let b0 = clean[i];
        let b1 = *clean.get(i + 1).ok_or_else(|| "截图 Base64 编码不完整".to_string())?;
        let b2 = clean.get(i + 2).copied().unwrap_or(b'=');
        let b3 = clean.get(i + 3).copied().unwrap_or(b'=');

        let v0 = decode_b64_char(b0).ok_or_else(|| "截图 Base64 包含非法字符".to_string())?;
        let v1 = decode_b64_char(b1).ok_or_else(|| "截图 Base64 包含非法字符".to_string())?;
        out.push((v0 << 2) | (v1 >> 4));

        if b2 != b'=' {
            let v2 = decode_b64_char(b2).ok_or_else(|| "截图 Base64 包含非法字符".to_string())?;
            out.push((v1 << 4) | (v2 >> 2));
            if b3 != b'=' {
                let v3 =
                    decode_b64_char(b3).ok_or_else(|| "截图 Base64 包含非法字符".to_string())?;
                out.push((v2 << 6) | v3);
            }
        } else if b3 != b'=' {
            return Err("截图 Base64 填充格式无效".into());
        }

        if out.len() > max_bytes {
            return Err(format!(
                "单张截图大小超出上限（最大 {} MiB）",
                max_bytes / (1024 * 1024)
            ));
        }
        i += 4;
    }

    if out.is_empty() {
        return Err("截图内容为空".into());
    }
    Ok(out)
}

/// 校验并解码用户附加截图到指定附件目录（最多 3 张，PNG/JPEG/WebP，单张 ≤ 2 MiB）。
pub fn materialize_repair_attachments(
    images: &[RepairImageAttachment],
    attachments_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    materialize_repair_attachments_prefixed(images, attachments_dir, "image")
}

/// 带文件名前缀的附件落盘，用于多轮补充线索与问答回复不覆盖首轮截图。
pub fn materialize_repair_attachments_prefixed(
    images: &[RepairImageAttachment],
    attachments_dir: &Path,
    prefix: &str,
) -> Result<Vec<PathBuf>, String> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    if images.len() > MAX_REPAIR_IMAGES {
        return Err(format!("最多支持上传 {MAX_REPAIR_IMAGES} 张截图"));
    }
    fs::create_dir_all(attachments_dir)
        .map_err(|e| format!("创建截图临时目录失败: {e}"))?;

    let safe_prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let prefix = if safe_prefix.is_empty() {
        "image"
    } else {
        safe_prefix.as_str()
    };

    let mut paths = Vec::with_capacity(images.len());
    for (idx, img) in images.iter().enumerate() {
        let ext = extension_for_mime(&img.mime_type)?;
        let bytes = decode_base64_bounded(&img.data_base64, MAX_REPAIR_IMAGE_BYTES)?;
        let file_path = attachments_dir.join(format!("{prefix}-{}.{ext}", idx + 1));
        fs::write(&file_path, &bytes)
            .map_err(|e| format!("写入截图附件 {} 失败: {e}", img.name))?;
        paths.push(file_path);
    }
    Ok(paths)
}

/// 为手动「AI 修复」解析健康引擎顺序：
/// 优先选用故障组件之外的其他健康 CLI（严格遵守 Codex -> Claude Code -> Antigravity CLI），
/// 若故障组件本身是 CLI 且仍可正常启动，则追加在队列末尾作为最后兜底。
pub async fn resolve_manual_repair_engines(
    bundle: &OfflineBundle,
    managed_bin_dir: &Path,
    candidates: &[DoctorCandidate],
    broken_cli: Option<ComponentId>,
) -> Vec<ResolvedDoctorEngine> {
    let mut engines =
        doctor::resolve_doctor_engines(bundle, managed_bin_dir, candidates, broken_cli).await;

    if let Some(broken_id) = broken_cli.filter(|id| id.is_cli()) {
        if !engines.iter().any(|e| e.engine == broken_id) {
            if let Some(cand) = candidates.iter().find(|c| c.engine == broken_id) {
                if let Some(installed_bin) = cli::detect_managed_cli(broken_id, managed_bin_dir) {
                    if verify::verify_cli_version(broken_id, &installed_bin)
                        .await
                        .is_ok()
                    {
                        engines.push(ResolvedDoctorEngine {
                            engine: broken_id,
                            binary: installed_bin,
                            model: cand.model.clone(),
                            candidate_models: cand.candidate_models.clone(),
                            from_installed: true,
                            is_codex_package_archive: false,
                        });
                    }
                }
            }
        }
    }

    engines
}

/// 根据服务端 SKILL、用户所选组件/故障选项与补充描述构造定向排障上下文。
#[allow(clippy::too_many_arguments)]
pub fn build_manual_repair_fault(
    component_key: &str,
    request: &AiRepairRequest,
    repair_config: &InstallerRepairConfig,
    bin_dir: &Path,
    home_dir: &Path,
    log_file_path: Option<PathBuf>,
    install_progress: Vec<ComponentProgressBrief>,
    image_paths: Vec<PathBuf>,
    fallback_component_id: ComponentId,
) -> FaultContext {
    let comp_id = repair_component_to_id(component_key).unwrap_or(fallback_component_id);
    let comp_label = repair_component_label(component_key);
    let cfg_dirs = ccswitch::resolve_ccswitch_config_dir_overrides(home_dir);

    let preset = repair_config
        .components
        .iter()
        .find(|c| c.id.eq_ignore_ascii_case(component_key));

    let mut selected_symptoms: Vec<String> = Vec::new();
    if let Some(p) = preset {
        for issue_id in &request.issue_ids {
            if let Some(opt) = p.issues.iter().find(|o| o.id == *issue_id) {
                let prompt = if opt.symptom_prompt.trim().is_empty() {
                    opt.description.trim()
                } else {
                    opt.symptom_prompt.trim()
                };
                selected_symptoms.push(format!("- 【{}】：{}", opt.label, prompt));
            }
        }
    }

    let mut symptom_lines = Vec::new();
    if !selected_symptoms.is_empty() {
        symptom_lines.push(format!(
            "用户勾选的问题现象：\n{}",
            selected_symptoms.join("\n")
        ));
    }
    let custom = request.custom_description.trim();
    if !custom.is_empty() {
        symptom_lines.push(format!("用户补充描述：{custom}"));
    }
    if symptom_lines.is_empty() {
        symptom_lines.push(format!("用户请求对「{comp_label}」执行全面体检与修复。"));
    }

    let config_paths_note = format!(
        "当前生效配置路径：Claude=`{}`、Codex=`{}`、Antigravity=`{}`、Grok=`{}`、CC Switch=`{}`",
        cfg_dirs.claude_dir.join("settings.json").display(),
        cfg_dirs.codex_dir.join("config.toml").display(),
        cfg_dirs.agy_config_dir.join("config.json").display(),
        cfg_dirs.grok_dir.join("config.toml").display(),
        home_dir.join(".cc-switch").display(),
    );

    let acceptance_criteria = match component_key {
        "claude" => vec![
            format!(
                "Claude Code 配置文件 {} 有效且指向 Token Matrix 网关，无 ANTHROPIC_MODEL / ANTHROPIC_API_KEY / ANTHROPIC_SMALL_FAST_MODEL / apiKeyHelper 等冲突残留，且各档位映射正确",
                cfg_dirs.claude_dir.join("settings.json").display()
            ),
            "Orca 启动 PATH 优先解析到受管 claude 二进制".into(),
            "确定性探针验证 Claude Code 精选主模型全部通过".into(),
        ],
        "codex" => vec![
            format!(
                "Codex 配置文件 {} 有效：model_provider=\"OpenAI\"，[model_providers.OpenAI] 指向 Token Matrix 网关（base_url 含 /v1、requires_openai_auth=false、experimental_bearer_token 非空、http_headers 含非空 x-openai-actor-authorization），[features].image_generation=true，不破坏原 auth.json，且无未识别桌面端 computer_use 键",
                cfg_dirs.codex_dir.join("config.toml").display()
            ),
            "若存在 ~/.cc-switch/cc-switch.db，已清理指向 Token Matrix 的历史重复 Codex 旧卡（如 tokenmatrix-*），保留唯一最新 id=\"token-matrix\" 且绝不误删用户第三方中转卡；严禁配置全局 OPENAI_API_KEY 或修改 .system/imagegen".into(),
            "Orca 启动 PATH 优先解析到受管 codex 二进制".into(),
            "确定性探针验证 Codex CLI 精选主模型全部通过".into(),
        ],
        "agy" => vec![
            format!(
                "Antigravity 配置文件 {} gateway 指向 Token Matrix，且 antigravity-cli/settings.json 无冲突 modelProvider",
                cfg_dirs.agy_config_dir.join("config.json").display()
            ),
            "Orca 启动 PATH 优先解析到受管 agy 二进制".into(),
            "确定性探针验证 Antigravity CLI 精选主模型全部通过".into(),
        ],
        "grok" => vec![
            format!(
                "Grok Build 配置文件 {} 有效：[models].default 非空且对应 [model.\"<default>\"] 指向 Token Matrix /v1 网关、api_key 非空且非 PROXY_MANAGED、api_backend=\"responses\"、context_window > 0",
                cfg_dirs.grok_dir.join("config.toml").display()
            ),
            "Orca 启动 PATH 优先解析到官方标准 grok 二进制（~/.grok/bin）".into(),
            "确定性探针验证 Grok Build 精选主模型全部通过".into(),
        ],
        "orca" => vec![
            "本机已安装可用的 Orca 桌面端主程序".into(),
            "Orca 启动 PATH 与所有已授权 CLI 的持久化配置全部清洁无冲突".into(),
            "CC Switch 无 PROXY_MANAGED 代理锁冲突".into(),
        ],
        "ccswitch" => vec![
            "本机已安装可用的 CC Switch 桌面端主程序".into(),
            "CC Switch 无残留 PROXY_MANAGED 占位符且配置同步安全通过".into(),
            "各已授权 CLI 配置文件清洁且指向 Token Matrix".into(),
        ],
        _ => vec![
            "Orca 启动 PATH 优先解析到受管 CLI，所有已授权 CLI 配置文件清洁无冲突".into(),
            "CC Switch 无残留 PROXY_MANAGED 冲突".into(),
            "所有已授权且已安装的 CLI 均通过真实模型连通性验证".into(),
        ],
    };

    let goal = format!(
        "定位并彻底修复「{comp_label}」异常（{config_paths_note}）"
    );
    let deterministic_error = format!(
        "{}\n{}",
        symptom_lines.join("\n"),
        config_paths_note
    );

    FaultContext {
        component: comp_id,
        component_title: comp_label,
        stage: "manual_ai_repair",
        goal,
        acceptance_criteria,
        deterministic_error,
        offline_artifact_path: None,
        expected_sha256: None,
        target_os: std::env::consts::OS,
        target_arch: std::env::consts::ARCH,
        managed_bin_dir: bin_dir.to_path_buf(),
        home_dir: home_dir.to_path_buf(),
        log_file_path,
        recent_log_file: "recent-install.log".into(),
        install_progress,
        round: 1,
        max_rounds: MAX_REPAIR_ROUNDS,
        previous_attempts: Vec::new(),
        skill_markdown: Some(repair_config.skill_markdown.clone()),
        image_paths,
        interactive: false,
        outcome_file: doctor::REPAIR_OUTCOME_FILE.into(),
        conversation: Vec::new(),
        user_notes: Vec::new(),
        prior_steps_summary: Vec::new(),
        probe_nonce: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{BundleManifest, BundleMode};
    use std::collections::BTreeMap;

    #[test]
    fn decodes_valid_base64_with_data_url_and_enforces_limits() {
        // "hello" -> aGVsbG8=
        let decoded = decode_base64_bounded("data:image/png;base64,aGVsbG8=", 1024).unwrap();
        assert_eq!(decoded, b"hello");

        let plain = decode_base64_bounded("aGVs\nbG8=", 1024).unwrap();
        assert_eq!(plain, b"hello");

        let too_large = decode_base64_bounded("aGVsbG8=", 3).unwrap_err();
        assert!(too_large.contains("上限"));

        let bad_char = decode_base64_bounded("@@@!", 1024).unwrap_err();
        assert!(bad_char.contains("非法"));
    }

    #[test]
    fn materialize_attachments_validates_count_mime_and_writes_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_img = RepairImageAttachment {
            name: "err.png".into(),
            mime_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
        };
        let written =
            materialize_repair_attachments(&[ok_img.clone()], tmp.path()).unwrap();
        assert_eq!(written.len(), 1);
        assert!(written[0].ends_with("image-1.png"));
        assert!(written[0].is_file());

        // 超过 3 张应拒绝
        let four = vec![ok_img.clone(), ok_img.clone(), ok_img.clone(), ok_img];
        let err_count = materialize_repair_attachments(&four, tmp.path()).unwrap_err();
        assert!(err_count.contains("最多支持上传 3 张"));

        // 不支持的 MIME 应拒绝
        let bad_mime = RepairImageAttachment {
            name: "a.svg".into(),
            mime_type: "image/svg+xml".into(),
            data_base64: "aGVsbG8=".into(),
        };
        let err_mime = materialize_repair_attachments(&[bad_mime], tmp.path()).unwrap_err();
        assert!(err_mime.contains("不支持的图片格式"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manual_repair_engines_prioritize_other_healthy_clis_and_append_broken_cli_last() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let ok_script = "#!/bin/sh\necho '1.0.0'\nexit 0\n";
        for name in ["codex", "claude", "agy"] {
            let p = bin_dir.join(name);
            fs::write(&p, ok_script).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let bundle = OfflineBundle {
            root: tmp.path().to_path_buf(),
            manifest: BundleManifest {
                schema_version: 1,
                target: "macos-arm64".into(),
                mode: BundleMode::Offline,
                stub: false,
                download_base_url: None,
                components: BTreeMap::new(),
            },
        };
        let candidates = vec![
            DoctorCandidate {
                engine: ComponentId::Codex,
                model: "gpt-6.3-astra".into(),
                candidate_models: vec!["gpt-6.3-astra".into()],
            },
            DoctorCandidate {
                engine: ComponentId::Claude,
                model: "claude-sonnet-5-5".into(),
                candidate_models: vec!["claude-sonnet-5-5".into()],
            },
            DoctorCandidate {
                engine: ComponentId::Agy,
                model: "gemini-4-carbon".into(),
                candidate_models: vec!["gemini-4-carbon".into()],
            },
        ];

        // 修复 Codex 时：先用 Claude -> Agy，最后才回退 Codex 自身
        let engines = resolve_manual_repair_engines(
            &bundle,
            &bin_dir,
            &candidates,
            Some(ComponentId::Codex),
        )
        .await;
        assert_eq!(
            engines.iter().map(|e| e.engine).collect::<Vec<_>>(),
            vec![ComponentId::Claude, ComponentId::Agy, ComponentId::Codex]
        );
    }

    #[test]
    fn codex_manual_repair_fault_includes_imagegen_criteria_and_strict_guardrails() {
        let tmp = tempfile::tempdir().unwrap();
        let repair_cfg = crate::site_config::default_repair_config();
        let req = AiRepairRequest {
            component: "codex".into(),
            issue_ids: vec!["codex-imagegen-auth".into()],
            custom_description: "生图报错缺少 OPENAI_API_KEY".into(),
            images: Vec::new(),
        };
        let fault = build_manual_repair_fault(
            "codex",
            &req,
            &repair_cfg,
            &tmp.path().join("bin"),
            tmp.path(),
            None,
            Vec::new(),
            Vec::new(),
            ComponentId::Codex,
        );
        let criteria = fault.acceptance_criteria.join("\n");
        assert!(criteria.contains("x-openai-actor-authorization"));
        assert!(criteria.contains("image_generation=true"));
        assert!(criteria.contains("tokenmatrix-*"));
        assert!(criteria.contains("严禁配置全局 OPENAI_API_KEY"));
        assert!(criteria.contains(".system/imagegen"));
        assert!(fault.deterministic_error.contains("生图报错"));
        assert!(fault.deterministic_error.contains("x-openai-actor-authorization"));
    }
}
