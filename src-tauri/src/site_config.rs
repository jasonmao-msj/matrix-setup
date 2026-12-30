//! C 端官网安装器动态配置、验收探针窗口与量化上报客户端
//!
//! 职责：
//! 1. 拉取 `GET {website_root}/api/installer/config`：获取管理员精选主模型清单（旗舰/日常/普通）及 AI 修复 SKILL + 可点选故障预设；
//! 2. 探针窗口：`POST /api/installer/probe/start` 与 `POST /api/installer/probe/finish`，确保一次性安装验收不计入 C 端用量明细；
//! 3. 量化结果上报：`POST /api/installer/reports`，向后台「安装包」监控页提交结构化成功/失败/AI 兜底/模型验收结果。

use crate::bundle::ComponentId;
use crate::diagnostics::Diagnostics;
use crate::installer::preflight::LegacyMigrationReport;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const CATALOG_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Codex CLI 原生网关模型目录查询参数（与 `token2api` `GET /v1/models?client_version=...` 对齐）。
const CODEX_CATALOG_PROBE_QUERY: &str = "client_version=0.178.0";
const MAX_REPORT_PAYLOAD_BYTES: usize = 250 * 1024;

static REPORT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CuratedProbeModel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tier: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProbeModelsByFamily {
    #[serde(default)]
    pub gpt: Vec<CuratedProbeModel>,
    #[serde(default)]
    pub claude: Vec<CuratedProbeModel>,
    #[serde(default)]
    pub gemini: Vec<CuratedProbeModel>,
    #[serde(default)]
    pub grok: Vec<CuratedProbeModel>,
    /// 面向未来新模型家族的动态扩展桶（如 `deepseek` / `qwen` 等），避免官网新增家族时破坏反序列化。
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Vec<CuratedProbeModel>>,
}

impl ProbeModelsByFamily {
    pub fn for_family(&self, family: &str) -> &[CuratedProbeModel] {
        match family.trim().to_ascii_lowercase().as_str() {
            "gpt" => &self.gpt,
            "claude" => &self.claude,
            "gemini" => &self.gemini,
            "grok" => &self.grok,
            other => self.extra.get(other).map(Vec::as_slice).unwrap_or(&[]),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerRepairOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub symptom_prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerRepairComponentPreset {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub issues: Vec<InstallerRepairOption>,
}

fn default_repair_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerRepairConfig {
    #[serde(default = "default_repair_version")]
    pub version: u32,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub skill_markdown: String,
    #[serde(default)]
    pub components: Vec<InstallerRepairComponentPreset>,
}

/// 网关服务下发的客户端版本区间限制（留空/`None` 表示该侧不限制）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClientVersionConstraint {
    #[serde(
        default,
        alias = "min_version",
        alias = "minimumVersion",
        alias = "minimum_version"
    )]
    pub min_version: Option<String>,
    #[serde(
        default,
        alias = "max_version",
        alias = "maximumVersion",
        alias = "maximum_version"
    )]
    pub max_version: Option<String>,
}

impl ClientVersionConstraint {
    pub fn normalized(&self) -> Self {
        let clean = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Self {
            min_version: clean(&self.min_version),
            max_version: clean(&self.max_version),
        }
    }
}

/// 按组件划分的客户端版本限制（对应后台「系统设置 -> 网关服务」中的客户端限制配置）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClientConstraintsConfig {
    #[serde(default)]
    pub codex: Option<ClientVersionConstraint>,
    #[serde(default)]
    pub claude: Option<ClientVersionConstraint>,
    #[serde(default)]
    pub agy: Option<ClientVersionConstraint>,
    #[serde(default)]
    pub grok: Option<ClientVersionConstraint>,
    #[serde(default)]
    pub ccswitch: Option<ClientVersionConstraint>,
    #[serde(default)]
    pub orca: Option<ClientVersionConstraint>,
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, ClientVersionConstraint>,
}

impl ClientConstraintsConfig {
    pub fn for_component(&self, id: ComponentId) -> Option<&ClientVersionConstraint> {
        match id {
            ComponentId::Codex => self.codex.as_ref(),
            ComponentId::Claude => self.claude.as_ref(),
            ComponentId::Agy => self.agy.as_ref(),
            ComponentId::Grok => self.grok.as_ref(),
            ComponentId::Ccswitch => self.ccswitch.as_ref(),
            ComponentId::Orca => self.orca.as_ref(),
        }
        .or_else(|| self.extra.get(id.as_str()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerSiteConfig {
    #[serde(default)]
    pub probe_models: ProbeModelsByFamily,
    #[serde(default = "default_repair_config")]
    pub repair: InstallerRepairConfig,
    #[serde(default, alias = "client_constraints")]
    pub client_constraints: ClientConstraintsConfig,
    /// 经启动探活验证已开启 C 端精简主推过滤的 Codex 网关在线目录地址（`{gateway_v1}/models`）；
    /// 服务端尚未同步 `client_models.codex` 或离线不可达时为 `None`，自动安全降级至本地 `token-matrix-model-catalog.json`。
    #[serde(skip)]
    pub codex_remote_catalog_url: Option<String>,
    /// 经启动探活验证网关 `GET {gateway_root}/v1/models?limit=1000`（携带 `anthropic-version` 与 `claude-cli/` UA）
    /// 已返回精简主推 Claude 目录（全量含非空 `display_name` 且仅含精选 Claude 模型，无重定向）；
    /// 服务端尚未同步 `client_models.claude_code` 前保持 `false`，避免把主站数十个旧 Claude 模型倒灌进用户 Orca 下拉列表。
    #[serde(skip)]
    pub claude_gateway_discovery_enabled: bool,
}

impl Default for InstallerSiteConfig {
    fn default() -> Self {
        Self {
            probe_models: ProbeModelsByFamily::default(),
            repair: default_repair_config(),
            client_constraints: ClientConstraintsConfig::default(),
            codex_remote_catalog_url: None,
            claude_gateway_discovery_enabled: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProbeWindowStartResponse {
    pub eligible: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub nonce: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerPluginToken {
    pub access_token: String,
    #[serde(default)]
    pub token_type: String,
    pub scope: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeWindowSession {
    pub session_id: String,
    pub nonce: String,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProbeWindowExtendResponse {
    pub extended: bool,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbeResult {
    pub model: String,
    pub tier: String,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallGateReport {
    pub gate: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healed_by_ai: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReportDevice {
    pub os: String,
    pub arch: String,
    pub os_version: String,
    pub target: String,
    pub install_orca: bool,
    pub schema_version: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReportComponent {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub version: Option<String>,
    pub selected_model: Option<String>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<InstallGateReport>,
    pub model_probes: Vec<ModelProbeResult>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReportAiTask {
    pub component: String,
    pub stage: String,
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_verify_passed: Option<bool>,
    pub model: Option<String>,
    pub triggered: bool,
    pub outcome: String,
    pub rounds: u32,
    pub elapsed_ms: u64,
    pub error: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WalletPluginReport {
    /// "installed" | "already_ready" | "pending_host" | "skipped" | "failed"
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// "cos" | "embedded" | "existing" | "custom"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub handoff_written: bool,
    #[serde(default)]
    pub deferred: bool,
    /// "host_not_ready" | "cli_missing" | "stage_failed" | "approval_rejected" | "install_failed"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletPluginStatusUpdatePayload {
    pub report_key: String,
    pub app_version: String,
    pub wallet_plugin: WalletPluginReport,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReportPayload {
    pub report_key: String,
    pub app_version: String,
    pub outcome: String,
    pub ai_fallback: bool,
    pub ai_fallback_count: usize,
    pub ai_fallback_healed: bool,
    pub elapsed_ms: u64,
    pub trigger_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_failure_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_migration: Option<LegacyMigrationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_plugin: Option<WalletPluginReport>,
    pub device: InstallReportDevice,
    pub components: Vec<InstallReportComponent>,
    pub ai_tasks: Vec<InstallReportAiTask>,
    pub summary: String,
    pub error_message: Option<String>,
    pub logs: String,
}

#[derive(Debug, Deserialize)]
struct ReportReceipt {
    id: String,
}

#[derive(Debug, Deserialize)]
struct ProbeFinishResponse {
    #[serde(default)]
    settled: bool,
}

fn default_min_install_fen() -> i64 {
    crate::auth::INSTALL_MIN_BALANCE_FEN
}

fn default_min_install_e4() -> i64 {
    crate::auth::INSTALL_MIN_BALANCE_E4
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_min_install_fen<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_else(default_min_install_fen))
}

fn deserialize_min_install_e4<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_else(default_min_install_e4))
}

/// 官网 `GET /api/installer/balance` 返回的实时安装门禁、订阅状态与模型钱包余额。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerBalanceInfo {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub balance_fen: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub balance_e4: i64,
    #[serde(
        default = "default_min_install_fen",
        deserialize_with = "deserialize_min_install_fen"
    )]
    pub min_install_fen: i64,
    #[serde(
        default = "default_min_install_e4",
        deserialize_with = "deserialize_min_install_e4"
    )]
    pub min_install_e4: i64,
    pub eligible: bool,
    #[serde(default, alias = "eligibility_source")]
    pub eligibility_source: Option<String>,
    #[serde(
        default,
        alias = "has_active_subscription",
        deserialize_with = "deserialize_null_default"
    )]
    pub has_active_subscription: bool,
    #[serde(default, alias = "subscription_plan_name")]
    pub subscription_plan_name: Option<String>,
    #[serde(default, alias = "action_path")]
    pub action_path: Option<String>,
    #[serde(default)]
    pub notice: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub stale: bool,
}

impl InstallerBalanceInfo {
    /// 仅返回通过白名单前缀校验的合法相对路径，恶意 URL 或越权路径一律返回 `None`。
    pub fn safe_action_path(&self) -> Option<String> {
        crate::auth::sanitize_installer_action_path(self.action_path.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallerBalanceCheck {
    Eligible(InstallerBalanceInfo),
    Insufficient(InstallerBalanceInfo),
    Unavailable(String),
}

/// 内置默认中文 AI 修复 SKILL 与可点选故障预设（离线或服务端暂不可达时无缝降级使用）。
pub fn default_repair_config() -> InstallerRepairConfig {
    InstallerRepairConfig {
        version: 1,
        updated_at: None,
        skill_markdown: r#"# Token Matrix 安装器 AI 修复规范 (SKILL)

你是 Token Matrix 桌面安装器的 AI 修复助手。你的职责是在本机定位并彻底修复 Claude Code / Codex CLI / Antigravity CLI / Grok Build / Orca / CC Switch 的真实环境与配置问题。

## 核心规则
1. **绝不泄露或打印任何 API Key、Token、Cookie 或密码明文**。
2. **先读配置再改动**：修改任何配置文件前先检查原内容，保留用户自定义字段（`permissions`、`hooks`、`enabledPlugins`、`statusLine`、`theme`、`DISABLE_TELEMETRY`、`API_TIMEOUT_MS` 等）。
3. **检查自定义目录**：先读取 `~/.cc-switch/settings.json`，确认是否存在 `claudeConfigDir` / `codexConfigDir` / `agyConfigDir` / `grokConfigDir` 自定义配置目录。

## 分组件排查要点
### Claude Code (`~/.claude/settings.json`)
- **严禁写入 `ANTHROPIC_MODEL` 或 `ANTHROPIC_SMALL_FAST_MODEL`**（会锁死 `/model` 选择器并导致 CC Switch 把所有档位回填成同一个模型）。
- 清除遗留第三方供应商冲突键：顶层 `apiKeyHelper` / `apiBaseUrl` / `apiKey` / `primaryModel` / `smallFastModel` / `model` / `fallbackModel` / `modelOverrides` / `modelPicker` / `advisorModel` / `awsAuthRefresh` / `awsCredentialExport` / `gcpAuthRefresh`；`env` 下第三方 `ANTHROPIC_API_KEY`、`AWS_*`、`VERTEX_REGION_*`、`CLAUDE_CODE_USE_*`、`CLAUDE_CODE_OAUTH_*` 等。
- 仅保留 `ANTHROPIC_AUTH_TOKEN`、`ANTHROPIC_BASE_URL`（指向 `https://token-matrix.com`）、`CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY = "1"`（开启网关动态模型发现）以及对应档位的 `ANTHROPIC_DEFAULT_OPUS_MODEL` / `ANTHROPIC_DEFAULT_SONNET_MODEL` / `ANTHROPIC_DEFAULT_HAIKU_MODEL` / `ANTHROPIC_DEFAULT_FABLE_MODEL`（只写对应家族，绝不跨档位回填），并保留用户自行添加的 `ANTHROPIC_CUSTOM_MODEL_OPTION*`。

### Codex CLI（官方 Standalone 完整包、`~/.codex/config.toml`、在线模型目录）
- **报错 `this CLI has no complete local package` 或后台 Daemon 失败**：Codex 0.157+ 要求官方完整包布局（`~/.codex/packages/standalone/<version>/` 内含 `codex-package.json`、`codex-resources` 及伴生程序），不能仅凭单个裸 `codex.exe` 运行。用 `where codex` / `which -a codex` 核对第一顺位命中路径，清理旧版私有目录（如 `%LOCALAPPDATA%\TokenMatrix\bin`）残缺单文件并确保 Windows 通过 `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`（Junction）、macOS/Linux 通过 `~/.local/bin/codex`（Symlink）命中官方完整包；若存在僵死旧进程占管道，结束旧进程后复验。
- 确保 `config.toml` 中 `model_provider = "OpenAI"`、`web_search = "live"`、`[features]` 包含 `api_key_model_discovery = true` 与 `image_generation = true`，且 `[model_providers.OpenAI]` 指向 `https://token-matrix.com/v1`（必须含 `/v1`）、`wire_api = "responses"`、`requires_openai_auth = false`、`experimental_bearer_token` 非空、`http_headers` 含非空 `x-openai-actor-authorization`（如 `"x-openai-actor-authorization" = "local-image-extension"`）；移除桌面端遗留且 CLI 未识别的 `computer_use.windows.always_allowed_app_ids` 及顶层废弃键。
- **Codex/Orca 生图提示拒绝当前密钥或缺少 `OPENAI_API_KEY`**：
  - 按序检查并补齐 `~/.codex/config.toml` 四要素（`[model_providers.OpenAI].base_url` 含 `/v1`、`requires_openai_auth = false`、`experimental_bearer_token` 非空、`http_headers` 含非空 `x-openai-actor-authorization`）及 `[features].image_generation = true`；
  - 检查 `~/.cc-switch/cc-switch.db` 中 `app_type = 'codex'` 是否残留历史重复的旧 Token Matrix 卡片（如 `id = "tokenmatrix-*"` 且指向 `token-matrix.com`，误切旧卡会把生图和路由洗坏），精准清理旧卡并确保唯一的 `id = "token-matrix"` 为最新配置与激活状态（**严禁删除用户第三方中转供应商卡**）；
  - **严禁引导用户配置全局 `OPENAI_API_KEY` 环境变量，严禁修改 `.system/imagegen`**；
  - 修复完成后提醒用户：若已打开 Codex Desktop / Orca，需重启应用以加载最新 `config.toml`。
- 优先使用官网在线目录 `model_catalog_url = "https://www.token-matrix.com/api/catalog/codex"` 并**移除静态 `model_catalog_json`**（否则 Codex 会跳过在线发现）；仅当在线目录暂不可用时才降级保留本地 `model_catalog_json = "token-matrix-model-catalog.json"`。
- **切勿删除或覆写 `~/.codex/auth.json`**（保留用户原有的 ChatGPT OAuth 或官方凭据，便于随时切回原配置）。

### Antigravity CLI (`~/.gemini/config/config.json`)
- 确保 `gateway.enabled = true`、`gateway.url = "https://token-matrix.com"`、`gateway.apiKey` 非 `PROXY_MANAGED`。
- 检查 `~/.gemini/antigravity-cli/settings.json`，如存在冲突的 `modelProvider` 键则移除。
- 如本机第三方 `~/.gemini/config/mcp_config.json` 含非法工具 Schema 导致 CLI 报错，定位并提示或隔离异常 MCP 条目。

### Grok Build (`~/.grok/config.toml`)
- 确认 `~/.grok/bin`（Windows 为 `%USERPROFILE%\.grok\bin`）位于用户 PATH 且 `grok --version` 正常返回。
- 确认 `~/.grok/config.toml` 包含 `[models].default` 以及对应的 `[model."<default>"]` 表（字段完整：`model`、`base_url = "https://token-matrix.com/v1"`、`name = "Token Matrix"`、非空且非 `PROXY_MANAGED` 的 `api_key`、`api_backend = "responses"`、`context_window = 500000`），且保留用户原有 `[cli]` / `[ui]` / `[mcp_servers]` 段落。
- 如 `cc-switch.db` 已存在，核对 `app_type = 'grokbuild'` 的当前激活卡片与 `~/.cc-switch/settings.json` 中的 `currentProviderGrokbuild` 一致。

### Orca 与 PATH
- 确认官方标准工具目录（Windows：`%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`、`%USERPROFILE%\.local\bin` 与 `%USERPROFILE%\.grok\bin`；macOS/Linux：`~/.local/bin` 与 `~/.grok/bin`）在登录 Shell 与系统 PATH 中第一顺位命中，清理 Windows HKLM（如 `Program Files\nodejs\codex.cmd`）、旧 `TokenMatrix\bin` 或 `~/.zshrc` 中 `nvm` / `oh-my-zsh` 造成的旧版 PATH 遮蔽。
- 检查宿主环境变量是否残留覆盖网关的 `ANTHROPIC_*` / `OPENAI_*` / `XAI_*` 变量。

### CC Switch (`~/.cc-switch/`)
- 如 CC Switch 未运行但 Live 配置残留 `PROXY_MANAGED` 占位符，清理占位符并复位 `proxy_config` 开关。
- 如 `cc-switch.db` 中 `app_type = 'codex'` 残留历史旧深链/旧版本重复创建的 Token Matrix 旧卡（如 `id = "tokenmatrix-*"` 且指向 `token-matrix.com`），精准清理这些重复旧卡并保持唯一 `id = "token-matrix"` 为最新完整配置（绝不误删用户自有第三方中转卡）。
- 确保 `settings.json` 中的 `currentProviderClaude` / `currentProviderCodex` / `currentProviderAgy` / `currentProviderGrokbuild` 与数据库 `providers.is_current` 一致。
"#
        .trim()
        .to_owned(),
        components: vec![
            InstallerRepairComponentPreset {
                id: "claude".into(),
                label: "Claude Code".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "claude-model-list".into(),
                        label: "模型列表不对 / 用不了 Opus".into(),
                        description: "切换 /model 时只看到单个模型，或 Opus/Sonnet/Haiku 档位混乱".into(),
                        symptom_prompt: "用户在 Claude Code 或 Orca 中遇到模型列表异常或无法切换到 Opus/Sonnet/Haiku 对应档位。请检查 ~/.claude/settings.json 与 ~/.cc-switch/settings.json，彻底清除残留的 ANTHROPIC_MODEL、ANTHROPIC_SMALL_FAST_MODEL、顶层 model/modelOverrides/apiKeyHelper 等冲突键，并确保各档位 ANTHROPIC_DEFAULT_*_MODEL 映射准确。".into(),
                    },
                    InstallerRepairOption {
                        id: "claude-connect-fail".into(),
                        label: "发消息报错 / 无法连接".into(),
                        description: "提示 401/403、找不到模型、代理报错或请求超时".into(),
                        symptom_prompt: "用户使用 Claude Code 发送消息时无法连接或报错。请检查 ~/.claude/settings.json 的 ANTHROPIC_BASE_URL、ANTHROPIC_AUTH_TOKEN、遗留 ANTHROPIC_API_KEY / PROXY_MANAGED、宿主环境变量及网络代理冲突。".into(),
                    },
                    InstallerRepairOption {
                        id: "claude-not-found".into(),
                        label: "找不到 claude 命令或版本过旧".into(),
                        description: "Orca 或终端里提示未安装或调用了旧版 claude".into(),
                        symptom_prompt: "系统 PATH 中存在旧版 claude 遮蔽受管目录，或受管目录中的 claude 无法启动。请检查 PATH 顺序与可执行文件权限并修复。".into(),
                    },
                ],
            },
            InstallerRepairComponentPreset {
                id: "codex".into(),
                label: "Codex CLI".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "codex-incomplete-package".into(),
                        label: "报无完整本地包 / Daemon 启动失败".into(),
                        description: "提示 this CLI has no complete local package 或后台服务无法启动".into(),
                        symptom_prompt: "用户反馈 Codex 启动提示 this CLI has no complete local package 或后台 Daemon 启动失败。请用 where / which -a 检查第一顺位命中的 codex 路径，确认是否指向缺少 codex-package.json 的旧版单文件副本，清理旧残留并核对 ~/.codex/packages/standalone 完整包与 Junction/Symlink 入口，必要时结束僵死后台进程后复验。".into(),
                    },
                    InstallerRepairOption {
                        id: "codex-model-missing".into(),
                        label: "看不到最新 GPT 模型".into(),
                        description: "Orca 或 Codex 中缺少旗舰/日常模型选项".into(),
                        symptom_prompt: "用户在 Codex CLI 或 Orca 中看不到最新 GPT 主模型。请检查 ~/.codex/config.toml 中 [features].api_key_model_discovery = true 且 [model_providers.OpenAI].model_catalog_url 指向官网 /api/catalog/codex（同时不要残留静态 model_catalog_json 屏蔽在线发现）；若在线目录不可达则确认本地 token-matrix-model-catalog.json 完整。".into(),
                    },
                    InstallerRepairOption {
                        id: "codex-auth-401".into(),
                        label: "提示 401 / 要求登录 ChatGPT".into(),
                        description: "被旧 ChatGPT OAuth 凭据或 keyring 覆盖导致鉴权失败".into(),
                        symptom_prompt: "Codex CLI 提示 401 或要求登录 ChatGPT。请检查 ~/.codex/config.toml 中 model_provider = \"OpenAI\" 且 [model_providers.OpenAI] 正确配置了 base_url（含 /v1）、requires_openai_auth = false、experimental_bearer_token 与 http_headers 中的 x-openai-actor-authorization，并清理冲突的 profile/base_url 及 cc-switch.db 历史重复 tokenmatrix-* 旧卡，勿破坏用户原 auth.json。".into(),
                    },
                    InstallerRepairOption {
                        id: "codex-imagegen-auth".into(),
                        label: "生图报错 / 提示缺少 OPENAI_API_KEY".into(),
                        description: "Codex 或 Orca 内置生图提示拒绝当前密钥或缺少 OPENAI_API_KEY".into(),
                        symptom_prompt: "用户在 Codex 或 Orca 内置生图时提示拒绝当前密钥或缺少 OPENAI_API_KEY。请检查并补齐 ~/.codex/config.toml 四要素（[model_providers.OpenAI].base_url 含 /v1、requires_openai_auth = false、experimental_bearer_token 非空、http_headers 含非空 x-openai-actor-authorization）以及 [features].image_generation = true，并清理 ~/.cc-switch/cc-switch.db 残留的历史重复 Token Matrix Codex 旧卡（如 tokenmatrix-*，绝不误删用户第三方中转卡）。严禁配置全局 OPENAI_API_KEY 环境变量或修改 .system/imagegen；修复后提醒用户重启已打开的 Codex Desktop / Orca 以加载最新 config.toml。".into(),
                    },
                    InstallerRepairOption {
                        id: "codex-start-fail".into(),
                        label: "启动报错 / 缺少运行库".into(),
                        description: "执行 codex 闪退或提示缺少伴随文件".into(),
                        symptom_prompt: "Codex CLI 无法启动或缺少伴随文件。请检查受管目录文件完整性、执行权限、macOS quarantine 属性或杀软拦截。".into(),
                    },
                ],
            },
            InstallerRepairComponentPreset {
                id: "agy".into(),
                label: "Antigravity CLI".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "agy-connect-fail".into(),
                        label: "Gemini 模型无法连接或鉴权失败".into(),
                        description: "gateway 配置失效或被 modelProvider 覆盖".into(),
                        symptom_prompt: "Antigravity CLI 无法通过 Token Matrix 网关调用 Gemini 模型。请检查 ~/.gemini/config/config.json 的 gateway 配置，以及 ~/.gemini/antigravity-cli/settings.json 是否存在冲突的 modelProvider 键。".into(),
                    },
                    InstallerRepairOption {
                        id: "agy-mcp-broken".into(),
                        label: "提示 MCP 工具 Schema 报错".into(),
                        description: "第三方 mcp_config.json 导致无法正常对话".into(),
                        symptom_prompt: "Antigravity CLI 因第三方 mcp_config.json 工具 Schema 非法报错。请定位 ~/.gemini/config/mcp_config.json 中的异常条目并修复或隔离备份。".into(),
                    },
                ],
            },
            InstallerRepairComponentPreset {
                id: "grok".into(),
                label: "Grok Build".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "grok-connect-fail".into(),
                        label: "Grok 对话报错 / 提示未登录".into(),
                        description: "config.toml 路由失效、要求 xAI 登录或残留代理占位符".into(),
                        symptom_prompt: "Grok Build 无法通过 Token Matrix 网关调用 Grok 模型或弹出 xAI 登录。请检查 ~/.grok/config.toml（及 ~/.cc-switch/settings.json 中 grokConfigDir）是否包含完整的 [models].default 与 [model.\"<default>\"] 配置（base_url 指向 Token Matrix /v1、api_key 非空且非 PROXY_MANAGED、api_backend = \"responses\"、context_window > 0），并核对宿主是否存在冲突的 XAI_API_KEY / XAI_BASE_URL 环境变量。".into(),
                    },
                    InstallerRepairOption {
                        id: "grok-model-missing".into(),
                        label: "看不到最新 Grok 模型 / 报 unknown model id".into(),
                        description: "Grok CLI 或 Orca 中找不到 grok-4.7 等最新模型".into(),
                        symptom_prompt: "用户在 Grok Build 或 Orca 中看不到最新 Grok 模型或报 unknown model id。请检查 ~/.grok/config.toml 中的 [models].default 与 [model.\"<model>\"] 映射是否完整且与网关授权模型一致。".into(),
                    },
                    InstallerRepairOption {
                        id: "grok-not-found".into(),
                        label: "找不到 grok 命令或启动报错".into(),
                        description: "Orca 或终端里提示未安装 grok 或命中旧版".into(),
                        symptom_prompt: "系统 PATH 中缺少 ~/.grok/bin（Windows 为 %USERPROFILE%\\.grok\\bin）或存在旧版 grok 遮蔽。请检查 PATH 优先级、可执行权限及 quarantine 属性并修复。".into(),
                    },
                ],
            },
            InstallerRepairComponentPreset {
                id: "orca".into(),
                label: "Orca".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "orca-path-shadowed".into(),
                        label: "Orca 里命中了旧版 CLI / 多版本冲突".into(),
                        description: "电脑装过多个版本，Orca 终端启动的是旧版或残缺版 CLI".into(),
                        symptom_prompt: "用户反馈 Orca 中调用的 CLI 命中了旧版或残缺版本。请模拟 Orca 新壳环境检查 which -a / where 的第一顺位路径，排查旧版私有 bin 目录、全局 npm 或 ~/.zshrc 中 nvm/oh-my-zsh 对 PATH 的遮蔽，统一到官方标准安装入口并完成复验。".into(),
                    },
                    InstallerRepairOption {
                        id: "orca-cli-missing".into(),
                        label: "Orca 里识别不到已装工具".into(),
                        description: "打开 Orca 后提示未检测到 Codex / Claude Code / Antigravity".into(),
                        symptom_prompt: "Orca 无法识别已安装的 CLI 工具。请检查用户 PATH（含 macOS launchctl / shell profile / Windows 用户注册表 PATH）是否将受管工具目录置顶，并确认各 CLI 可正常执行 --version。".into(),
                    },
                    InstallerRepairOption {
                        id: "orca-launch-fail".into(),
                        label: "Orca 打不开或版本异常".into(),
                        description: "点击打开 Orca 无响应、闪退或仍是旧版".into(),
                        symptom_prompt: "Orca 桌面应用无法启动或版本异常。请检查 Orca 安装路径、残留进程锁或签名属性并修复。".into(),
                    },
                ],
            },
            InstallerRepairComponentPreset {
                id: "ccswitch".into(),
                label: "CC Switch".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "ccswitch-proxy-residue".into(),
                        label: "本地代理残留 (PROXY_MANAGED)".into(),
                        description: "关闭 CC Switch 后客户端仍指向本地代理导致断网".into(),
                        symptom_prompt: "客户端配置中残留 CC Switch 的 PROXY_MANAGED 本地代理占位符。请检查 CC Switch 进程与数据库 proxy_config，清理孤儿占位符并恢复 Token Matrix 直连配置。".into(),
                    },
                    InstallerRepairOption {
                        id: "ccswitch-not-selected".into(),
                        label: "CC Switch 里未选中 Token Matrix".into(),
                        description: "供应商列表看不到 Token Matrix 或未激活".into(),
                        symptom_prompt: "CC Switch 未正确显示或激活 Token Matrix 供应商。请检查 ~/.cc-switch/cc-switch.db 的 providers.is_current 以及 ~/.cc-switch/settings.json 中的 currentProviderClaude / currentProviderCodex / currentProviderAgy。".into(),
                    },
                ],
            },
            InstallerRepairComponentPreset {
                id: "general".into(),
                label: "通用环境".into(),
                issues: vec![
                    InstallerRepairOption {
                        id: "general-network-proxy".into(),
                        label: "网络 / 系统代理导致全部连不上".into(),
                        description: "本机代理环境变量或失效代理影响连接 Token Matrix".into(),
                        symptom_prompt: "用户所有客户端均无法连接 Token Matrix。请检查系统代理环境变量（HTTP_PROXY/HTTPS_PROXY/ALL_PROXY）、宿主覆盖环境变量（ANTHROPIC_*/OPENAI_*）及全部客户端配置。".into(),
                    },
                    InstallerRepairOption {
                        id: "general-full-check".into(),
                        label: "一键全面体检并修复".into(),
                        description: "不确定具体原因，全面排查 PATH、配置残留与三端连通性".into(),
                        symptom_prompt: "请对本机 Token Matrix 安装环境做全面体检：核查受管工具目录与 PATH 优先级、清理 Claude/Codex/Antigravity 配置冲突与 PROXY_MANAGED 残留，并确保已授权的 CLI 均可通过真实模型验证。".into(),
                    },
                ],
            },
        ],
    }
}

fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "127.0.0.1" | "localhost" | "::1" | "[::1]"))
        })
        .unwrap_or(false)
}

fn build_http_client(force_direct: bool) -> Result<Client, String> {
    build_http_client_with_timeout(force_direct, REQUEST_TIMEOUT)
}

fn build_http_client_with_timeout(force_direct: bool, timeout: Duration) -> Result<Client, String> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT.min(timeout))
        .timeout(timeout)
        .user_agent(format!("TokenMatrixSetup/{}", env!("CARGO_PKG_VERSION")));
    if force_direct {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

fn build_no_redirect_http_client(direct: bool, timeout: Duration) -> Result<Client, String> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT.min(timeout))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("matrix-setup/", env!("CARGO_PKG_VERSION")));
    if direct {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化无重定向 HTTP 客户端失败: {e}"))
}

/// 校验 Codex 在线模型目录响应体是否严格满足 Codex `ModelsResponse` 结构与 C 端精简主推门控：
/// 1. 非空 `models[]` 且每项含非空 `slug` 与 `display_name`；
/// 2. 防止未配置 `client_models.codex` 时将主站全量几十个历史 GPT 模型倒灌进 Codex：
///    - 已知官网精选列表 `expected_ids` 非空时，要求返回条目数 `<= expected_ids.len() + 2` 且至少命中 1 个精选模型；
///    - 未知精选列表时，要求条目数 `<= 10`。
pub fn is_valid_codex_curated_catalog_body(body: &[u8], expected_ids: &[String]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let Some(models) = val.get("models").and_then(serde_json::Value::as_array) else {
        return false;
    };
    if models.is_empty() {
        return false;
    }
    let mut slugs: Vec<&str> = Vec::with_capacity(models.len());
    for m in models {
        let Some(slug) = m
            .get("slug")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        let display_ok = m
            .get("display_name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !display_ok {
            return false;
        }
        slugs.push(slug);
    }
    if !expected_ids.is_empty() {
        let max_allowed = expected_ids.len().saturating_add(2);
        let hits_expected = slugs.iter().any(|slug| {
            expected_ids
                .iter()
                .any(|exp| exp.trim().eq_ignore_ascii_case(slug))
        });
        models.len() <= max_allowed && hits_expected
    } else {
        models.len() <= 10
    }
}

pub fn is_valid_codex_remote_catalog_body(body: &[u8]) -> bool {
    is_valid_codex_curated_catalog_body(body, &[])
}

/// 校验 Claude 网关发现接口（`GET /v1/models?limit=1000` 带 `anthropic-version` 与 `claude-cli/` UA）的响应体
/// 是否严格符合精简主推 Claude 目录契约：
/// 1. `data` 非空数组；
/// 2. 每项 `id` 均含 `claude` 或 `anthropic`（拒绝多家族 `/v1/models`）；
/// 3. 每项均带非空字符串 `display_name`（拒绝 `null` 或缺字段触发 Claude Code Zod 静默丢弃）；
/// 4. 精简主推门控（防未同步 `client_models.claude_code` 时把主站 20+ 历史模型倒灌进 Orca）：
///    - `expected_ids` 非空时：条目数 `<= expected_ids.len() + 2` 且至少命中 1 个精选 ID；
///    - `expected_ids` 为空时：条目数 `<= 10` 且至少有 1 项拥有友好 `display_name`（`display_name != id`）。
pub fn is_valid_claude_curated_catalog_body(body: &[u8], expected_ids: &[String]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let Some(data) = val.get("data").and_then(serde_json::Value::as_array) else {
        return false;
    };
    if data.is_empty() {
        return false;
    }
    let mut ids: Vec<&str> = Vec::with_capacity(data.len());
    let mut has_friendly_name = false;
    for item in data {
        let Some(id) = item
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        let lower = id.to_ascii_lowercase();
        if !(lower.contains("claude") || lower.contains("anthropic")) {
            return false;
        }
        let Some(display_name) = item
            .get("display_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        if !display_name.eq_ignore_ascii_case(id) {
            has_friendly_name = true;
        }
        ids.push(id);
    }
    if !expected_ids.is_empty() {
        let max_allowed = expected_ids.len().saturating_add(2);
        let hits_expected = ids.iter().any(|id| {
            expected_ids
                .iter()
                .any(|exp| exp.trim().eq_ignore_ascii_case(id))
        });
        data.len() <= max_allowed && hits_expected
    } else {
        data.len() <= 10 && has_friendly_name
    }
}

pub fn is_valid_claude_gateway_catalog_body(body: &[u8]) -> bool {
    is_valid_claude_curated_catalog_body(body, &[])
}

/// 探测网关原生 Codex 目录端点 `GET {gateway_v1}/models?client_version=0.178.0`（携带 `codex_cli_rs/` UA 与 Bearer Key）
/// 是否已启用 `client_models.codex` 精简主推过滤（直出 HTTP 200，禁止重定向）。
/// 返回 `Some("{gateway_v1}/models")` 表示可安全切换 Codex 至网关在线动态发现；
/// 返回 `None` 时自动降级至本地静态 `model_catalog_json`。
pub async fn probe_codex_gateway_discovery(
    gateway_v1: &str,
    api_key: Option<&str>,
    expected_ids: &[String],
) -> Option<String> {
    let base = gateway_v1.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let catalog_url = format!("{base}/models");
    let probe_url = format!("{catalog_url}?{CODEX_CATALOG_PROBE_QUERY}");
    let loopback = is_loopback_url(&probe_url);
    let make_req = |c: &Client| {
        let mut req = c
            .get(&probe_url)
            .header("User-Agent", "codex_cli_rs/0.178.0 (TokenMatrixSetup)");
        if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.bearer_auth(key);
        }
        req
    };
    let primary = build_no_redirect_http_client(loopback, CATALOG_PROBE_TIMEOUT).ok()?;
    let resp = match make_req(&primary).send().await {
        Ok(r) => r,
        Err(_) if !loopback => {
            let direct = build_no_redirect_http_client(true, CATALOG_PROBE_TIMEOUT).ok()?;
            make_req(&direct).send().await.ok()?
        }
        Err(_) => return None,
    };
    if resp.status().as_u16() != 200 {
        return None;
    }
    let body = read_bounded(resp).await.ok()?;
    if is_valid_codex_curated_catalog_body(&body, expected_ids) {
        Some(catalog_url)
    } else {
        None
    }
}

/// 探测网关入口 `GET {gateway_root}/v1/models?limit=1000`（带 `anthropic-version: 2023-06-01` 与 `claude-cli/` UA）
/// 是否已启用 `client_models.claude_code` 精简主推过滤（直出 HTTP 200，无重定向，全量含非空 `display_name` 且仅含精选 Claude 模型）。
/// 返回 `true` 才允许写入 `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY="1"`，确保服务端未配置前零旧模型倒灌。
pub async fn probe_claude_gateway_discovery(
    gateway_root: &str,
    api_key: Option<&str>,
    expected_ids: &[String],
) -> bool {
    let base = gateway_root.trim().trim_end_matches('/');
    if base.is_empty() {
        return false;
    }
    let url = format!("{base}/v1/models?limit=1000");
    let loopback = is_loopback_url(&url);
    let make_req = |c: &Client| {
        let mut req = c
            .get(&url)
            .header("anthropic-version", "2023-06-01")
            .header("User-Agent", "claude-cli/2.1.334 (external, sdk-cli)");
        if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.bearer_auth(key);
        }
        req
    };
    let Ok(primary) = build_no_redirect_http_client(loopback, CATALOG_PROBE_TIMEOUT) else {
        return false;
    };
    let resp = match make_req(&primary).send().await {
        Ok(r) => r,
        Err(_) if !loopback => {
            let Ok(direct) = build_no_redirect_http_client(true, CATALOG_PROBE_TIMEOUT) else {
                return false;
            };
            match make_req(&direct).send().await {
                Ok(r) => r,
                Err(_) => return false,
            }
        }
        Err(_) => return false,
    };
    if resp.status().as_u16() != 200 {
        return false;
    }
    let Ok(body) = read_bounded(resp).await else {
        return false;
    };
    is_valid_claude_curated_catalog_body(&body, expected_ids)
}

async fn read_bounded(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("读取响应体失败: {e}"))?
    {
        if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("服务端响应体积超出限制".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn send_with_direct_fallback<F>(url: &str, make_req: F) -> Result<reqwest::Response, String>
where
    F: Fn(&Client) -> reqwest::RequestBuilder,
{
    let loopback = is_loopback_url(url);
    let primary = build_http_client(loopback)?;
    match make_req(&primary).send().await {
        Ok(resp) => Ok(resp),
        Err(first_err) => {
            if loopback {
                return Err(format!("请求失败: {first_err}"));
            }
            let direct = build_http_client(true)?;
            make_req(&direct)
                .send()
                .await
                .map_err(|_| format!("请求失败: {first_err}"))
        }
    }
}

/// 生成符合 RFC 4122 形态的随机 UUID v4 字符串（零额外依赖）。
pub fn generate_report_uuid() -> String {
    let seq = REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update(std::env::consts::ARCH.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant RFC 4122
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// 从 `GET {site_root}/api/installer/config` 拉取最新主模型清单与 AI 修复配置。
pub async fn fetch_installer_config(site_root: &str) -> Result<InstallerSiteConfig, String> {
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/config");
    let resp = send_with_direct_fallback(&url, |c| c.get(&url)).await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("获取安装器配置失败 (HTTP {})", status.as_u16()));
    }
    let body = read_bounded(resp).await?;
    let mut cfg: InstallerSiteConfig =
        serde_json::from_slice(&body).map_err(|e| format!("解析安装器配置 JSON 失败: {e}"))?;

    // 兜底补齐空 SKILL 或空组件预设，确保 AI 修复弹窗始终可用
    let fallback = default_repair_config();
    if cfg.repair.skill_markdown.trim().is_empty() {
        cfg.repair.skill_markdown = fallback.skill_markdown;
    }
    if cfg.repair.components.is_empty() {
        cfg.repair.components = fallback.components;
    }
    Ok(cfg)
}

/// 从 `GET {site_root}/api/installer/balance` 实时核验当前 API Key 是否满足安装门禁（有效订阅或模型钱包达标）。
pub async fn fetch_installer_balance(
    site_root: &str,
    api_key: &str,
    log: &Diagnostics,
) -> InstallerBalanceCheck {
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/balance");
    let resp = match send_with_direct_fallback(&url, |c| {
        c.get(&url).header("Authorization", format!("Bearer {api_key}"))
    })
    .await
    {
        Ok(r) => r,
        Err(err) => {
            log.write_stage(
                "INFO",
                "balance.check",
                format!("官网余额接口暂不可达，回退网关校验: {err}"),
                Some(api_key),
            );
            return InstallerBalanceCheck::Unavailable(err);
        }
    };
    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        log.write_stage(
            "INFO",
            "balance.check",
            format!("官网余额接口返回 HTTP {code}，回退网关校验"),
            Some(api_key),
        );
        return InstallerBalanceCheck::Unavailable(format!("HTTP {code}"));
    }
    let body = match read_bounded(resp).await {
        Ok(b) => b,
        Err(err) => return InstallerBalanceCheck::Unavailable(err),
    };
    let mut info: InstallerBalanceInfo = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return InstallerBalanceCheck::Unavailable(format!("解析余额响应失败: {err}"));
        }
    };
    // 对服务端下发的 actionPath 立即做白名单净化，拒收任何非白名单或外链路径
    info.action_path = info.safe_action_path();
    info.notice = info
        .notice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Diagnostics::redact(s, Some(api_key)));
    // 严格信任服务端 eligible 判定，绝不在本地强乘 balance_e4 >= INSTALL_MIN_BALANCE_E4
    if info.eligible {
        InstallerBalanceCheck::Eligible(info)
    } else {
        InstallerBalanceCheck::Insufficient(info)
    }
}

/// 向官网 `POST {site_root}/api/plugin/oauth/exchange-installer` 换发一枚仅具 `wallet:read` 权限的
/// Orca 钱包只读凭据（`tmo_...`），失败时静默返回 `None`（绝不阻断安装，也不暴露原始 API Key）。
pub async fn exchange_installer_plugin_token(
    site_root: &str,
    api_key: &str,
    log: &Diagnostics,
) -> Option<InstallerPluginToken> {
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/plugin/oauth/exchange-installer");
    let payload = json!({
        "clientId": "orca-wallet",
        "deviceLabel": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
    });
    let resp = match send_with_direct_fallback(&url, |c| {
        c.post(&url).bearer_auth(api_key).json(&payload)
    })
    .await
    {
        Ok(r) => r,
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("换发 Orca 钱包只读凭据跳过（网络未连通）: {err}"),
                Some(api_key),
            );
            return None;
        }
    };
    if !resp.status().is_success() {
        log.write_stage(
            "INFO",
            "orca.plugin",
            format!(
                "换发 Orca 钱包只读凭据未就绪 (HTTP {})，用户首次打开可走官网一键授权",
                resp.status().as_u16()
            ),
            Some(api_key),
        );
        return None;
    }
    let body = read_bounded(resp).await.ok()?;
    let token: InstallerPluginToken = serde_json::from_slice(&body).ok()?;
    if !token.access_token.starts_with("tmo_") || token.scope.trim() != "wallet:read" {
        return None;
    }
    Some(token)
}

/// 尝试为一次性安装验收开启免用量记录探针窗口；网络或资格不满足时静默返回 `None`（绝不阻断安装）。
pub async fn start_probe_window(
    site_root: &str,
    api_key: &str,
    models: &[String],
    log: &Diagnostics,
) -> Option<ProbeWindowSession> {
    if models.is_empty() {
        return None;
    }
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/probe/start");
    let payload = json!({ "models": models });

    let resp = match send_with_direct_fallback(&url, |c| {
        c.post(&url).bearer_auth(api_key).json(&payload)
    })
    .await
    {
        Ok(r) => r,
        Err(err) => {
            log.write_stage(
                "INFO",
                "probe.window",
                format!("开启安装验收窗口未连通（按普通验收继续）: {err}"),
                Some(api_key),
            );
            return None;
        }
    };

    let code = resp.status().as_u16();
    if !resp.status().is_success() {
        log.write_stage(
            "INFO",
            "probe.window",
            format!("安装验收窗口未激活 (HTTP {code})，按普通验收继续"),
            Some(api_key),
        );
        return None;
    }

    let body = read_bounded(resp).await.ok()?;
    let parsed: ProbeWindowStartResponse = serde_json::from_slice(&body).ok()?;
    if !parsed.eligible {
        log.write_stage(
            "INFO",
            "probe.window",
            format!(
                "安装验收窗口未启用 (reason={})",
                parsed.reason.as_deref().unwrap_or("ineligible")
            ),
            Some(api_key),
        );
        return None;
    }

    let session_id = parsed.session_id.filter(|s| !s.trim().is_empty())?;
    let nonce = parsed.nonce.filter(|s| !s.trim().is_empty())?;
    log.write_stage(
        "INFO",
        "probe.window",
        format!(
            "已开启一次性安装验收会话 (models={})",
            models.len()
        ),
        Some(api_key),
    );
    Some(ProbeWindowSession {
        session_id,
        nonce,
        expires_at: parsed.expires_at,
    })
}

/// 为进行中的安装验收窗口续期（长耗时自愈或重试期间防止窗口提前过期；旧服务端返回 404 或网络异常时静默跳过）。
pub async fn extend_probe_window(
    site_root: &str,
    api_key: &str,
    session_id: &str,
    log: &Diagnostics,
) -> Option<Option<String>> {
    let clean_session = session_id.trim();
    if clean_session.is_empty() {
        return None;
    }
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/probe/extend");
    let payload = json!({ "sessionId": clean_session });

    let resp = match send_with_direct_fallback(&url, |c| {
        c.post(&url).bearer_auth(api_key).json(&payload)
    })
    .await
    {
        Ok(r) => r,
        Err(err) => {
            log.write_stage(
                "INFO",
                "probe.window",
                format!("续期安装验收会话未连通（继续使用当前会话）: {err}"),
                Some(api_key),
            );
            return None;
        }
    };

    if !resp.status().is_success() {
        log.write_stage(
            "INFO",
            "probe.window",
            format!("安装验收会话续期跳过 (HTTP {})", resp.status().as_u16()),
            Some(api_key),
        );
        return None;
    }

    let body = read_bounded(resp).await.ok()?;
    let parsed: ProbeWindowExtendResponse = serde_json::from_slice(&body).ok()?;
    if parsed.extended {
        log.write_stage(
            "INFO",
            "probe.window",
            format!(
                "已续期安装验收会话 (expiresAt={})",
                parsed.expires_at.as_deref().unwrap_or("unknown")
            ),
            Some(api_key),
        );
        Some(parsed.expires_at)
    } else {
        log.write_stage(
            "INFO",
            "probe.window",
            format!(
                "安装验收会话未续期 (reason={})",
                parsed.reason.as_deref().unwrap_or("skipped")
            ),
            Some(api_key),
        );
        None
    }
}

/// 关闭安装验收窗口（无论验收通过还是失败都应尽力调用）。
pub async fn finish_probe_window(
    site_root: &str,
    api_key: &str,
    session_id: &str,
    log: &Diagnostics,
) -> bool {
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/probe/finish");
    let payload = json!({ "sessionId": session_id });

    let resp = match send_with_direct_fallback(&url, |c| {
        c.post(&url).bearer_auth(api_key).json(&payload)
    })
    .await
    {
        Ok(r) => r,
        Err(err) => {
            log.write_stage(
                "WARN",
                "probe.window",
                format!("结束安装验收会话请求失败（不影响安装结果）: {err}"),
                Some(api_key),
            );
            return false;
        }
    };

    if !resp.status().is_success() {
        log.write_stage(
            "WARN",
            "probe.window",
            format!(
                "结束安装验收会话返回 HTTP {}",
                resp.status().as_u16()
            ),
            Some(api_key),
        );
        return false;
    }

    let settled = read_bounded(resp)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<ProbeFinishResponse>(&b).ok())
        .is_some_and(|r| r.settled);
    log.write_stage(
        "INFO",
        "probe.window",
        format!("已结束安装验收会话 (settled={settled})"),
        Some(api_key),
    );
    settled
}

/// 提交结构化安装/修复量化报告至 `POST {site_root}/api/installer/reports`（包体严格裁剪 ≤ 256 KiB）。
pub async fn submit_install_report(
    site_root: &str,
    api_key: &str,
    payload: &InstallReportPayload,
) -> Result<String, String> {
    let mut bounded = payload.clone();
    // 裁剪日志确保总 JSON 包体不超过 250 KiB（留余量在 256 KiB 限制内）
    let mut serialized =
        serde_json::to_vec(&bounded).map_err(|e| format!("序列化安装报告失败: {e}"))?;
    if serialized.len() > MAX_REPORT_PAYLOAD_BYTES {
        let excess = serialized.len() - MAX_REPORT_PAYLOAD_BYTES;
        if bounded.logs.len() > excess + 1024 {
            let mut cut = excess + 1024;
            while cut < bounded.logs.len() && !bounded.logs.is_char_boundary(cut) {
                cut += 1;
            }
            bounded.logs = bounded.logs[cut..].to_owned();
        } else {
            bounded.logs.clear();
        }
        serialized =
            serde_json::to_vec(&bounded).map_err(|e| format!("序列化裁剪后安装报告失败: {e}"))?;
    }

    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/reports");
    let resp = send_with_direct_fallback(&url, |c| {
        c.post(&url)
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serialized.clone())
    })
    .await?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "提交安装报告失败 (HTTP {})",
            status.as_u16()
        ));
    }
    let body = read_bounded(resp).await?;
    if let Ok(receipt) = serde_json::from_slice::<ReportReceipt>(&body) {
        if !receipt.id.trim().is_empty() {
            return Ok(receipt.id);
        }
    }
    Ok(bounded.report_key)
}

/// 延迟补装完成后，按原装机 `reportKey` 向官网回传 Orca 钱包插件最终激活状态（best-effort，兼容旧版服务端 404）。
pub async fn submit_wallet_plugin_status_update(
    site_root: &str,
    api_key: &str,
    payload: &WalletPluginStatusUpdatePayload,
) -> Result<(), String> {
    let serialized =
        serde_json::to_vec(payload).map_err(|e| format!("序列化钱包插件状态回传失败: {e}"))?;
    let base = site_root.trim().trim_end_matches('/');
    let url = format!("{base}/api/installer/reports/plugin-status");
    let resp = send_with_direct_fallback(&url, |c| {
        c.post(&url)
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serialized.clone())
    })
    .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn default_repair_config_covers_all_seven_components() {
        let cfg = default_repair_config();
        assert!(!cfg.skill_markdown.is_empty());
        let ids: Vec<&str> = cfg.components.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["claude", "codex", "agy", "grok", "orca", "ccswitch", "general"]
        );
        for comp in &cfg.components {
            assert!(!comp.issues.is_empty(), "component {} missing issues", comp.id);
        }
        assert!(cfg.skill_markdown.contains("x-openai-actor-authorization"));
        assert!(cfg.skill_markdown.contains("image_generation = true"));
        assert!(cfg.skill_markdown.contains("严禁引导用户配置全局 `OPENAI_API_KEY`"));
        assert!(cfg.skill_markdown.contains(".system/imagegen"));
        assert!(cfg.skill_markdown.contains("Codex Desktop / Orca"));
        assert!(cfg.skill_markdown.contains("Grok Build"));
        assert!(cfg.skill_markdown.contains("~/.grok/config.toml"));
        assert!(cfg.skill_markdown.contains("grokbuild"));
        let grok_comp = cfg.components.iter().find(|c| c.id == "grok").unwrap();
        assert!(
            grok_comp.issues.iter().any(|i| i.id == "grok-connect-fail"),
            "grok preset should include grok-connect-fail"
        );
        let codex_comp = cfg.components.iter().find(|c| c.id == "codex").unwrap();
        let img_issue = codex_comp
            .issues
            .iter()
            .find(|i| i.id == "codex-imagegen-auth")
            .expect("codex preset should include codex-imagegen-auth");
        assert!(img_issue.symptom_prompt.contains("x-openai-actor-authorization"));
        assert!(img_issue.symptom_prompt.contains("image_generation = true"));
        assert!(img_issue.symptom_prompt.contains("严禁配置全局 OPENAI_API_KEY"));
        assert!(img_issue.symptom_prompt.contains(".system/imagegen"));
    }

    #[test]
    fn deserializes_grok_and_extensible_extra_families_and_client_constraints() {
        let raw = r#"{
            "probeModels": {
                "gpt": [{"id": "gpt-6.3-astra", "name": "GPT 6.3 Astra", "tier": "旗舰"}],
                "grok": [{"id": "grok-4.7", "name": "Grok 4.7", "tier": "旗舰"}],
                "deepseek": [{"id": "deepseek-r2", "name": "DeepSeek R2", "tier": "旗舰"}]
            },
            "clientConstraints": {
                "grok": {"minVersion": "1.0.122", "maxVersion": "1.9.0"},
                "deepseek": {"minVersion": "0.2.0"}
            }
        }"#;
        let cfg: InstallerSiteConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.probe_models.for_family("grok").len(), 1);
        assert_eq!(cfg.probe_models.for_family("grok")[0].id, "grok-4.7");
        assert_eq!(cfg.probe_models.for_family("deepseek").len(), 1);
        assert_eq!(cfg.probe_models.for_family("deepseek")[0].id, "deepseek-r2");
        assert!(cfg.probe_models.for_family("unknown").is_empty());

        let grok_c = cfg.client_constraints.grok.as_ref().unwrap();
        assert_eq!(grok_c.min_version.as_deref(), Some("1.0.122"));
        assert_eq!(grok_c.max_version.as_deref(), Some("1.9.0"));
        assert_eq!(
            cfg.client_constraints.extra["deepseek"].min_version.as_deref(),
            Some("0.2.0")
        );
    }

    #[test]
    fn generates_valid_uuid_v4_keys() {
        let a = generate_report_uuid();
        let b = generate_report_uuid();
        assert_eq!(a.len(), 36);
        assert_ne!(a, b);
        assert_eq!(&a[14..15], "4");
    }

    #[tokio::test]
    async fn fetches_config_runs_probe_window_and_submits_report_against_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("GET /api/installer/config") {
                    (
                        "200 OK",
                        r##"{"probeModels":{"gpt":[{"id":"gpt-6.3-astra","name":"GPT-6.3 Astra","tier":"旗舰"}],"claude":[{"id":"claude-opus-5-5","name":"Claude Opus 5.5","tier":"旗舰"}],"gemini":[{"id":"gemini-4-carbon","name":"Gemini 4 Carbon","tier":"旗舰"}]},"repair":{"version":2,"updatedAt":"2026-12-14T00:00:00Z","skillMarkdown":"# Custom Skill","components":[{"id":"claude","label":"Claude Code","issues":[{"id":"c1","label":"模型不对","description":"desc","symptomPrompt":"fix it"}]}]},"clientConstraints":{"codex":{"minVersion":"0.142.0","maxVersion":"0.200.0"},"claude":{"minVersion":"  ","maxVersion":null}}}"##,
                    )
                } else if first_line.starts_with("POST /api/installer/probe/start") {
                    (
                        "200 OK",
                        r#"{"eligible":true,"sessionId":"sess-1","nonce":"nonce-abc","expiresAt":"2026-12-14T01:00:00Z"}"#,
                    )
                } else if first_line.starts_with("POST /api/installer/probe/finish") {
                    ("200 OK", r#"{"settled":true}"#)
                } else if first_line.starts_with("POST /api/installer/reports") {
                    ("201 Created", r#"{"id":"rep-uuid-1"}"#)
                } else {
                    ("404 Not Found", r#"{}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let root = format!("http://{addr}");
        let log = Diagnostics::in_memory();

        let cfg = fetch_installer_config(&root).await.unwrap();
        assert_eq!(cfg.probe_models.gpt.len(), 1);
        assert_eq!(cfg.probe_models.gpt[0].id, "gpt-6.3-astra");
        assert_eq!(cfg.repair.version, 2);
        assert_eq!(cfg.repair.skill_markdown, "# Custom Skill");
        let codex_c = cfg
            .client_constraints
            .for_component(ComponentId::Codex)
            .unwrap()
            .normalized();
        assert_eq!(codex_c.min_version.as_deref(), Some("0.142.0"));
        assert_eq!(codex_c.max_version.as_deref(), Some("0.200.0"));
        let claude_c = cfg
            .client_constraints
            .for_component(ComponentId::Claude)
            .unwrap()
            .normalized();
        assert_eq!(claude_c.min_version, None);
        assert_eq!(claude_c.max_version, None);

        let session = start_probe_window(
            &root,
            "sk-test-probe-key",
            &["gpt-6.3-astra".into()],
            &log,
        )
        .await
        .unwrap();
        assert_eq!(session.session_id, "sess-1");
        assert_eq!(session.nonce, "nonce-abc");

        let settled = finish_probe_window(&root, "sk-test-probe-key", &session.session_id, &log).await;
        assert!(settled);

        let report_id = submit_install_report(
            &root,
            "sk-test-probe-key",
            &InstallReportPayload {
                report_key: generate_report_uuid(),
                app_version: "0.5.0".into(),
                outcome: "success".into(),
                ai_fallback: false,
                ai_fallback_count: 0,
                ai_fallback_healed: false,
                elapsed_ms: 1200,
                trigger_mode: "auto_install".into(),
                primary_failure_code: None,
                legacy_migration: None,
                wallet_plugin: Some(WalletPluginReport {
                    status: "installed".into(),
                    version: Some("1.2.1".into()),
                    source: Some("cos".into()),
                    handoff_written: true,
                    deferred: false,
                    reason_code: None,
                    elapsed_ms: Some(120),
                }),
                device: InstallReportDevice {
                    os: "macos".into(),
                    arch: "aarch64".into(),
                    os_version: "macos".into(),
                    target: "macos-arm64".into(),
                    install_orca: true,
                    schema_version: 2,
                },
                components: Vec::new(),
                ai_tasks: Vec::new(),
                summary: "ok".into(),
                error_message: None,
                logs: "log line".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(report_id, "rep-uuid-1");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_installer_balance_distinguishes_eligible_insufficient_and_unavailable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = format!("http://127.0.0.1:{}", addr.port());

        let server = tokio::spawn(async move {
            let responses = [
                (
                    200,
                    r#"{"balanceFen":500,"balanceE4":50000,"minInstallFen":1000,"minInstallE4":100000,"eligible":false,"stale":false}"#,
                ),
                (
                    200,
                    r#"{"balanceFen":1000,"balanceE4":100000,"minInstallFen":1000,"minInstallE4":100000,"eligible":true,"stale":false}"#,
                ),
                (404, r#"{"message":"not found"}"#),
            ];
            for (code, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /api/installer/balance "));
                assert!(req.contains("authorization: Bearer sk-bal-key") || req.contains("Authorization: Bearer sk-bal-key"));
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let log = Diagnostics::in_memory();
        match fetch_installer_balance(&root, "sk-bal-key", &log).await {
            InstallerBalanceCheck::Insufficient(info) => {
                assert_eq!(info.balance_e4, 50_000);
                assert!(!info.eligible);
            }
            other => panic!("expected Insufficient, got {other:?}"),
        }
        match fetch_installer_balance(&root, "sk-bal-key", &log).await {
            InstallerBalanceCheck::Eligible(info) => {
                assert_eq!(info.balance_e4, 100_000);
                assert!(info.eligible);
            }
            other => panic!("expected Eligible, got {other:?}"),
        }
        match fetch_installer_balance(&root, "sk-bal-key", &log).await {
            InstallerBalanceCheck::Unavailable(reason) => assert!(reason.contains("404")),
            other => panic!("expected Unavailable, got {other:?}"),
        }

        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_installer_balance_allows_pure_subscription_zero_balance_and_sanitizes_action_path() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = format!("http://127.0.0.1:{}", addr.port());

        let server = tokio::spawn(async move {
            let responses = [
                // 1. 纯订阅 ¥0 余额：eligible=true，必须直接放行并完整解析增量字段
                (
                    200,
                    r#"{"balanceFen":0,"balanceE4":0,"minInstallFen":1000,"minInstallE4":100000,"eligible":true,"eligibilitySource":"subscription","hasActiveSubscription":true,"subscriptionPlanName":"Pro 订阅","actionPath":"/console/subscription","notice":null,"stale":false}"#,
                ),
                // 2. 不满足门槛 + 合法相对路径 /console/subscription?from=installer + 自定义 notice
                (
                    200,
                    r#"{"balanceFen":0,"balanceE4":0,"minInstallFen":1000,"minInstallE4":100000,"eligible":false,"eligibilitySource":"none","hasActiveSubscription":false,"subscriptionPlanName":null,"actionPath":"/console/subscription?from=installer","notice":"请前往官网开通订阅或充值满 ¥10 后继续","stale":false}"#,
                ),
                // 3. 恶意 actionPath（外链）必须被净化为 None
                (
                    200,
                    r#"{"balanceFen":0,"balanceE4":0,"minInstallFen":1000,"minInstallE4":100000,"eligible":false,"actionPath":"https://evil.example/console/subscription","notice":"自定义拦截文案","stale":false}"#,
                ),
                // 4. 恶意协议相对/穿越 actionPath 必须被净化为 None，且显式 null 数值字段需回退默认门槛不报解析错误
                (
                    200,
                    r#"{"balanceFen":null,"balanceE4":null,"minInstallFen":null,"minInstallE4":null,"eligible":false,"hasActiveSubscription":null,"actionPath":"//evil.example/phish","stale":null}"#,
                ),
            ];
            for (code, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let log = Diagnostics::in_memory();
        match fetch_installer_balance(&root, "sk-sub-zero-key", &log).await {
            InstallerBalanceCheck::Eligible(info) => {
                assert_eq!(info.balance_e4, 0);
                assert!(info.eligible);
                assert_eq!(info.eligibility_source.as_deref(), Some("subscription"));
                assert!(info.has_active_subscription);
                assert_eq!(info.subscription_plan_name.as_deref(), Some("Pro 订阅"));
                assert_eq!(info.action_path.as_deref(), Some("/console/subscription"));
                assert_eq!(info.notice, None);
            }
            other => panic!("pure subscription ¥0 balance must be Eligible, got {other:?}"),
        }

        match fetch_installer_balance(&root, "sk-sub-zero-key", &log).await {
            InstallerBalanceCheck::Insufficient(info) => {
                assert!(!info.eligible);
                assert!(!info.has_active_subscription);
                assert_eq!(
                    info.action_path.as_deref(),
                    Some("/console/subscription?from=installer")
                );
                assert_eq!(
                    info.notice.as_deref(),
                    Some("请前往官网开通订阅或充值满 ¥10 后继续")
                );
            }
            other => panic!("expected Insufficient with subscription actionPath, got {other:?}"),
        }

        match fetch_installer_balance(&root, "sk-sub-zero-key", &log).await {
            InstallerBalanceCheck::Insufficient(info) => {
                assert_eq!(info.action_path, None, "malicious external URL must be stripped");
                assert_eq!(info.notice.as_deref(), Some("自定义拦截文案"));
            }
            other => panic!("expected Insufficient with stripped malicious actionPath, got {other:?}"),
        }

        match fetch_installer_balance(&root, "sk-sub-zero-key", &log).await {
            InstallerBalanceCheck::Insufficient(info) => {
                assert_eq!(info.action_path, None, "protocol-relative URL must be stripped");
                assert_eq!(info.balance_fen, 0);
                assert_eq!(info.balance_e4, 0);
                assert_eq!(info.min_install_fen, crate::auth::INSTALL_MIN_BALANCE_FEN);
                assert_eq!(info.min_install_e4, crate::auth::INSTALL_MIN_BALANCE_E4);
                assert!(!info.has_active_subscription);
                assert!(!info.stale);
            }
            other => panic!("expected Insufficient, got {other:?}"),
        }

        server.await.unwrap();
    }

    #[tokio::test]
    async fn submits_deferred_wallet_plugin_status_update_to_plugin_status_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = format!("http://127.0.0.1:{}", addr.port());

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            sock.write_all(resp.as_bytes()).await.unwrap();
            req
        });

        let payload = WalletPluginStatusUpdatePayload {
            report_key: "11111111-2222-4333-8444-555555555555".into(),
            app_version: "0.5.17".into(),
            wallet_plugin: WalletPluginReport {
                status: "installed".into(),
                version: Some("1.2.1".into()),
                source: Some("cos".into()),
                handoff_written: true,
                deferred: true,
                reason_code: None,
                elapsed_ms: Some(320),
            },
        };
        submit_wallet_plugin_status_update(&root, "sk-wallet-upd-key", &payload)
            .await
            .unwrap();

        let captured = server.await.unwrap();
        assert!(captured.starts_with("POST /api/installer/reports/plugin-status "));
        assert!(
            captured.contains("Authorization: Bearer sk-wallet-upd-key")
                || captured.contains("authorization: Bearer sk-wallet-upd-key")
        );
        assert!(captured.contains("\"reportKey\":\"11111111-2222-4333-8444-555555555555\""));
        assert!(captured.contains("\"deferred\":true"));
        assert!(captured.contains("\"status\":\"installed\""));
    }

    #[tokio::test]
    async fn probes_codex_remote_catalog_and_rejects_invalid_or_missing_endpoints() {
        assert!(is_valid_codex_remote_catalog_body(
            br#"{"models":[{"slug":"gpt-6.3-astra","display_name":"GPT-6.3 Astra"}]}"#
        ));
        assert!(!is_valid_codex_remote_catalog_body(br#"{"models":[]}"#));
        assert!(!is_valid_codex_remote_catalog_body(
            br#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#
        ));
        assert!(!is_valid_codex_remote_catalog_body(
            br#"{"models":[{"slug":""}]}"#
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gw_v1 = format!("http://127.0.0.1:{}/v1", addr.port());
        let expected_codex = vec!["gpt-6.3-astra".to_owned(), "gpt-6.2-sol".to_owned()];

        let many_models: Vec<serde_json::Value> = (0..15)
            .map(|i| serde_json::json!({"slug": format!("gpt-5.{i}"), "display_name": format!("GPT-5.{i}")}))
            .collect();
        let many_body = serde_json::json!({ "models": many_models }).to_string();

        let server = tokio::spawn(async move {
            let responses = vec![
                (
                    200,
                    r#"{"models":[{"slug":"gpt-6.3-astra","display_name":"GPT-6.3 Astra"},{"slug":"gpt-6.2-sol","display_name":"GPT-6.2 Sol"}]}"#.to_owned(),
                ),
                (200, many_body),
                (404, r#"{"error":"not_found"}"#.to_owned()),
                (200, r#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#.to_owned()),
            ];
            for (code, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /v1/models?client_version=0.178.0 "));
                assert!(req.to_ascii_lowercase().contains("codex_cli_rs/"));
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let ok_url = probe_codex_gateway_discovery(&gw_v1, Some("sk-test"), &expected_codex).await;
        assert_eq!(ok_url.as_deref(), Some(format!("{gw_v1}/models").as_str()));
        // 未过滤的全量 15 个模型必须拒绝开启，防旧模型倒灌
        assert!(probe_codex_gateway_discovery(&gw_v1, Some("sk-test"), &expected_codex).await.is_none());
        assert!(probe_codex_gateway_discovery(&gw_v1, Some("sk-test"), &expected_codex).await.is_none());
        assert!(probe_codex_gateway_discovery(&gw_v1, Some("sk-test"), &expected_codex).await.is_none());

        server.await.unwrap();
    }

    #[tokio::test]
    async fn probes_claude_gateway_discovery_and_rejects_raw_multifamily_or_unfiltered_legacy() {
        let expected_claude = vec!["claude-opus-5-6".to_owned(), "claude-sonnet-5-6".to_owned()];
        assert!(is_valid_claude_curated_catalog_body(
            br#"{"object":"list","data":[{"id":"claude-opus-5-6","display_name":"Claude Opus 5.6"}]}"#,
            &expected_claude,
        ));
        // 主站多家族 /v1/models 混入 gpt/gemini 或缺 display_name 时必须拒绝
        assert!(!is_valid_claude_gateway_catalog_body(
            br#"{"object":"list","data":[{"id":"claude-opus-5-6"},{"id":"gpt-6.3-astra"}]}"#
        ));
        assert!(!is_valid_claude_gateway_catalog_body(
            br#"{"object":"list","data":[{"id":"claude-opus-5-6","display_name":null}]}"#
        ));
        // 即使全是 claude 家族，若未配置精简白名单导致返回 20+ 历史裸 ID（display_name == id），必须拒绝
        let legacy_20: Vec<serde_json::Value> = (0..20)
            .map(|i| serde_json::json!({"id": format!("claude-legacy-{i}"), "display_name": format!("claude-legacy-{i}")}))
            .collect();
        let legacy_body = serde_json::json!({"object": "list", "data": legacy_20}).to_string();
        assert!(!is_valid_claude_curated_catalog_body(legacy_body.as_bytes(), &expected_claude));
        assert!(!is_valid_claude_curated_catalog_body(legacy_body.as_bytes(), &[]));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = format!("http://127.0.0.1:{}", addr.port());

        let server = tokio::spawn(async move {
            let responses = vec![
                (
                    "200 OK",
                    "",
                    r#"{"object":"list","data":[{"id":"claude-opus-5-6","display_name":"Claude Opus 5.6"}]}"#.to_owned(),
                ),
                ("200 OK", "", legacy_body),
                (
                    "200 OK",
                    "",
                    r#"{"object":"list","data":[{"id":"claude-opus-5-6","display_name":"Claude Opus 5.6"},{"id":"gpt-6.3-astra","display_name":"GPT-6.3 Astra"}]}"#.to_owned(),
                ),
                ("302 Found", "Location: https://www.token-matrix.com/v1/models\r\n", "".to_owned()),
                ("404 Not Found", "", r#"{"error":"not_found"}"#.to_owned()),
            ];
            for (status, extra_hdr, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /v1/models?limit=1000 "));
                assert!(req.to_ascii_lowercase().contains("anthropic-version: 2023-06-01"));
                assert!(req.to_ascii_lowercase().contains("claude-cli/"));
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        assert!(probe_claude_gateway_discovery(&root, Some("sk-test"), &expected_claude).await);
        assert!(!probe_claude_gateway_discovery(&root, Some("sk-test"), &expected_claude).await);
        assert!(!probe_claude_gateway_discovery(&root, Some("sk-test"), &expected_claude).await);
        assert!(!probe_claude_gateway_discovery(&root, Some("sk-test"), &expected_claude).await);
        assert!(!probe_claude_gateway_discovery(&root, Some("sk-test"), &expected_claude).await);

        server.await.unwrap();
    }
}

