//! Orca 钱包插件 COS 优先签名分发、原子目录热替换与首次零登录只读凭据交接模块。
//!
//! 职责：
//! 1. 在 `matrix-setup` 安装/核验完 Orca 后，通过官网 `POST /api/plugin/oauth/exchange-installer`
//!    换发一枚仅具 `wallet:read` 权限的只读凭据（`tmo_...`），原子写入
//!    `~/.token-matrix/orca-wallet-handoff.json`（Unix 强制 `0600`），供插件首次启动认领并立即转存进
//!    Orca 原生系统钥匙串（`orca.secrets`）后删除中转文件——绝不向插件传递模型 API Key。
//! 2. 联机（`BundleMode::Thin`）安装时优先从官网 `GET /api/downloads/orca-wallet/latest` 拉取国内 COS 托管的
//!    签名 `.bundle.json.gz`，严格校验固定 Ed25519 公钥（`k1`）、压缩/解压字节上限、结构白名单与 `minOrca`
//!    版本约束；任何网络/签名/兼容性异常均静默回退至随安装器内嵌的离线副本，绝不阻断装机。
//! 3. 所有写入 `~/.token-matrix/orca-wallet-plugin/current` 均通过防符号链接/重解析点校验、跨进程 `.update.lock`
//!    互斥锁、同文件系统 `.staging-*` 暂存与双步原子重命名（带 Windows 重试退避与失败强制回滚）完成，
//!    并严格执行防降级保护，不会覆盖已自更新至更新版本的健康 `current/` 目录。
//! 4. 通过本机 `orca` CLI（严格排除 GUI `Orca.exe`）完成插件启用、旧版 `jasonmao-msj.wallet` 平滑迁移、
//!    历史路径原地凭据保留升级，且全部自动审批严格 **fail-closed** 核验 `ap1-[0-9a-f]{32}` 指纹、
//!    `local.wallet` 标识与最小权限白名单。

use crate::bundle::BundleMode;
use crate::diagnostics::Diagnostics;
use crate::site_config::{self, InstallerPluginToken, WalletPluginReport};
use crate::update::{parse_semver, validate_host_ips_not_private};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use flate2::read::GzDecoder;
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

pub const DEFAULT_ORCA_WALLET_PLUGIN_SOURCE: &str = "jasonmao-msj/token-matrix-orca-wallet";
pub const EMBEDDED_WALLET_PLUGIN_VERSION: &str = "1.2.0";
const EMBEDDED_MIN_ORCA_VERSION: &str = "1.4.300";

/// 跨仓冻结信任锚：固定 Ed25519 发布验签公钥表（支持后续密钥轮换）。
const TRUSTED_WALLET_RELEASE_KEYS: &[(&str, &str)] = &[(
    "k1",
    "920979b86c56291dca5b406b3a3f4a22ed9587418bd47c6b6486246a2d56d946",
)];

/// 跨仓冻结限制常数（Contract §2 & §5）。
pub const WALLET_BUNDLE_MAX_WIRE_BYTES: usize = 512 * 1024;
pub const WALLET_BUNDLE_MAX_UNCOMPRESSED_BYTES: usize = 2 * 1024 * 1024;
const WALLET_LATEST_JSON_MAX_BYTES: usize = 64 * 1024;
const WALLET_BUNDLE_MAX_FILES: usize = 32;
const WALLET_BUNDLE_MAX_TOTAL_DECODED_BYTES: usize = 1024 * 1024;
const WALLET_BUNDLE_MAX_SINGLE_FILE_BYTES: usize = 512 * 1024;
const WALLET_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const WALLET_HTTP_TOTAL_TIMEOUT: Duration = Duration::from_secs(8);
const WALLET_HTTP_MAX_REDIRECTS: usize = 3;
const UPDATE_LOCK_STALE_MS: u64 = 120_000;
const STALE_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(5 * 60);
const WINDOWS_RENAME_BACKOFF_MS: &[u64] = &[80, 160, 300, 500, 800];
const PNG_MAGIC: &[u8; 8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
const UTF8_BOM: &[u8; 3] = &[0xEF, 0xBB, 0xBF];

const ORCA_CLI_FAST_TIMEOUT: Duration = Duration::from_secs(15);
const ORCA_CLI_INSTALL_TIMEOUT: Duration = Duration::from_secs(30);
const HANDOFF_REUSE_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const ALLOWED_PLUGIN_CAPABILITIES: &[&str] = &[
    "storage:own",
    "settings:own",
    "secrets:own",
    "notifications:show",
];
const ALLOWED_WALLET_PLUGIN_KEYS: &[&str] = &["local.wallet", "jasonmao-msj.wallet"];
const FORBIDDEN_CONTRIBUTES_KEYS: &[&str] = &[
    "hooks",
    "mcpServers",
    "customEditors",
    "newFiles",
    "vmRecipes",
];
const ALLOWED_BUNDLE_SUBDIR_EXTS: &[&str] = &[
    ".d.ts", ".ts", ".js", ".mjs", ".html", ".css", ".json", ".png", ".svg", ".webp",
];
const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];
const FORBIDDEN_JS_PROTOTYPE_SEGMENTS: &[&str] = &["__proto__", "constructor", "prototype"];

static TEMP_DIR_NONCE: AtomicU64 = AtomicU64::new(1);

/// 内嵌的官方 `token-matrix-orca-wallet` 精简离线包（仅内嵌运行必需 9 文件）：
/// 离线装机、COS 不可达或本机 Orca 版本不满足新版 `minOrca` 时的零外网兜底副本。
const EMBEDDED_WALLET_PLUGIN_FILES: &[(&str, &[u8])] = &[
    (
        "orca-plugin.json",
        include_bytes!("../../resources/orca-wallet-plugin/orca-plugin.json"),
    ),
    (
        "tsconfig.json",
        include_bytes!("../../resources/orca-wallet-plugin/tsconfig.json"),
    ),
    (
        "assets/icon.png",
        include_bytes!("../../resources/orca-wallet-plugin/assets/icon.png"),
    ),
    (
        "src/types.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/types.ts"),
    ),
    (
        "src/handoff.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/handoff.ts"),
    ),
    (
        "src/updater.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/updater.ts"),
    ),
    (
        "src/worker.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/worker.ts"),
    ),
    (
        "src/panel.html",
        include_bytes!("../../resources/orca-wallet-plugin/src/panel.html"),
    ),
    (
        "src/node-shims.d.ts",
        include_bytes!("../../resources/orca-wallet-plugin/src/node-shims.d.ts"),
    ),
];

#[derive(Debug, Clone, Copy)]
pub struct OrcaWalletPluginSetupOptions<'a> {
    pub installed_orca_version: Option<&'a str>,
    pub bundle_mode: BundleMode,
    pub allow_remote_fetch: bool,
}

impl Default for OrcaWalletPluginSetupOptions<'_> {
    fn default() -> Self {
        Self {
            installed_orca_version: None,
            bundle_mode: BundleMode::Thin,
            allow_remote_fetch: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrcaWalletPluginOutcome {
    /// 本次新装或升级成功
    Installed,
    /// 本机 Orca 已安装同版本或更新版本钱包插件，无需重复操作
    AlreadyReady,
    /// Orca 桌面宿主尚未运行（已预落盘验证后的插件目录与只读交接凭据，待打开 Orca 后自动补装）
    HostNotReady,
    /// 无法定位 orca CLI 或执行异常（已记录脱敏日志，不阻断主流程）
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaWalletPluginSetupResult {
    pub outcome: OrcaWalletPluginOutcome,
    pub report: WalletPluginReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletPluginListState {
    AlreadySatisfied { plugin_key: String, version: String },
    NeedsInstallOrUpgrade,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledWalletPlugin {
    pub plugin_key: String,
    pub version: String,
    pub status: String,
    pub needs_reconsent: bool,
    pub source_kind: Option<String>,
    pub source_path: Option<String>,
}

impl InstalledWalletPlugin {
    pub fn is_healthy(&self, min_version: &str) -> bool {
        if self.needs_reconsent
            || self.status.eq_ignore_ascii_case("error")
            || self.status.eq_ignore_ascii_case("needs-approval")
        {
            return false;
        }
        match (parse_semver(&self.version), parse_semver(min_version)) {
            (Some(installed), Some(req)) => installed.cmp_precedence(&req) != Ordering::Less,
            _ => false,
        }
    }

    pub fn source_points_to_dir(&self, target_dir: &Path) -> bool {
        let Some(raw) = self
            .source_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        if normalize_path_for_compare(raw)
            == normalize_path_for_compare(&target_dir.to_string_lossy())
        {
            return true;
        }
        let cleaned = raw.strip_prefix("file://").unwrap_or(raw);
        if let (Ok(a), Ok(b)) = (
            std::fs::canonicalize(Path::new(cleaned)),
            std::fs::canonicalize(target_dir),
        ) {
            return a == b;
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletPluginInstallAction {
    /// 已存在唯一且版本达标的健康 `local.wallet` 钱包插件，无需重新安装或升级
    AlreadySatisfied {
        plugin_key: String,
        version: String,
    },
    /// `local.wallet` 已指向稳定 `current/` 目录且版本偏低/异常，原地 `orca plugin update local.wallet`
    UpdateLocalInPlace,
    /// `local.wallet` 指向历史版本号目录（如 `v1.0.0`/`v1.1.0`）或无法原地更新，优先原地 `install current/` 保留密钥，失败再卸载重装
    ReinstallLocalFromCurrent,
    /// 尚未安装 `local.wallet`（或正在从 `jasonmao-msj.wallet` 迁移），直接从 `current/` 安装
    FreshInstallLocalFromCurrent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletPluginSyncPlan {
    /// 执行目标动作前需先卸载的旧版或重复钱包插件（如 `jasonmao-msj.wallet`）
    pub uninstall_before: Vec<String>,
    pub action: WalletPluginInstallAction,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WalletHandoffFile {
    access_token: String,
    api_origin: String,
    expires_at: String,
    key_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedApprovalChallenge {
    pub fingerprint: String,
    pub plugin_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWalletBundle {
    pub version: String,
    pub min_orca: String,
    pub published_at: String,
    pub files: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteWalletLatestResponse {
    version: String,
    #[serde(default)]
    min_orca: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    signature_key_id: String,
    #[serde(default)]
    signature: String,
    #[serde(default)]
    download_url: String,
    #[serde(default)]
    download_urls: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateLockMetadata {
    pid: u32,
    owner: String,
    started_at_ms: u64,
}

#[derive(Debug, Clone)]
struct StagedCurrentPlugin {
    dir: PathBuf,
    version: String,
    source_label: String,
    source_kind: &'static str,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn generate_rand8_hex() -> String {
    let seq = TEMP_DIR_NONCE.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_lowercase_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], String> {
    if !is_lowercase_sha256_hex(hex) {
        return Err("无效的 32 字节十六进制编码".into());
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[i * 2] as char)
            .to_digit(16)
            .ok_or_else(|| "十六进制解析失败".to_owned())?;
        let lo = (bytes[i * 2 + 1] as char)
            .to_digit(16)
            .ok_or_else(|| "十六进制解析失败".to_owned())?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Ok(out)
}

fn is_canonical_rfc4648_base64(s: &str) -> bool {
    if s.len() % 4 != 0 {
        return false;
    }
    let bytes = s.as_bytes();
    let mut padding_started = false;
    let mut pad_count = 0usize;
    for &b in bytes {
        if b == b'=' {
            padding_started = true;
            pad_count += 1;
            if pad_count > 2 {
                return false;
            }
        } else if padding_started {
            return false;
        } else if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'/') {
            return false;
        }
    }
    true
}

fn decode_strict_base64(s: &str) -> Result<Vec<u8>, String> {
    if !is_canonical_rfc4648_base64(s) {
        return Err("base64 格式不符合严格 RFC 4648 规范".into());
    }
    let decoded = BASE64_STANDARD
        .decode(s)
        .map_err(|e| format!("base64 解码失败: {e}"))?;
    if BASE64_STANDARD.encode(&decoded) != s {
        return Err("base64 非规范编码（存在冗余或非零填充位）".into());
    }
    Ok(decoded)
}

/// 严格稳定 SemVer 校验：`/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/`（拒绝 prerelease、前导零、前缀 `v` 与尾随垃圾）。
pub fn is_strict_stable_semver(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let valid_part = |p: &str| -> bool {
        !p.is_empty()
            && p.bytes().all(|ch| ch.is_ascii_digit())
            && (p.len() == 1 || !p.starts_with('0'))
            && p.parse::<u64>().is_ok()
    };
    valid_part(a) && valid_part(b) && valid_part(c) && Version::parse(s).is_ok()
}

/// 规范化 `minOrca` 字段（剥离可选前导 `>=` 并校验为严格稳定 SemVer `X.Y.Z`）。
fn normalize_strict_min_orca(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(">=").unwrap_or(trimmed).trim();
    if !is_strict_stable_semver(stripped) {
        return Err(format!("minOrca 版本格式非法: {raw}"));
    }
    Ok(stripped.to_owned())
}

fn parse_orca_version_loose(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(v) = parse_semver(trimmed) {
        return Some(v);
    }
    crate::installer::desktop::parse_normalized_semver(trimmed)
}

/// 严格按 Orca 引擎 SemVer 2.0.0 语义比对已安装 Orca 版本是否满足 `min_orca` 约束：
/// - 支持裸版本 `"1.4.300"`（语义等价于 `>=1.4.300`）及范围表达式 `>=`、`>`、`<=`、`<`、`=`、`^`、`~` 与空格组合条件；
/// - 预发布版本严格小于同号正式版（如 `1.4.300-beta.1 < 1.4.300`，不满足 `>=1.4.300`）；
/// - 忽略 `+build` 构建元数据（`Version::cmp_precedence`）。
pub fn orca_version_satisfies_min(installed_orca_version: &str, min_orca_range: &str) -> bool {
    let Some(installed) = parse_orca_version_loose(installed_orca_version) else {
        return false;
    };
    let tokens: Vec<&str> = min_orca_range
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }

    for token in tokens {
        let (op, ver_raw) = if let Some(rest) = token.strip_prefix(">=") {
            (">=", rest)
        } else if let Some(rest) = token.strip_prefix("<=") {
            ("<=", rest)
        } else if let Some(rest) = token.strip_prefix("==") {
            ("=", rest)
        } else if let Some(rest) = token.strip_prefix('>') {
            (">", rest)
        } else if let Some(rest) = token.strip_prefix('<') {
            ("<", rest)
        } else if let Some(rest) = token.strip_prefix('=') {
            ("=", rest)
        } else if let Some(rest) = token.strip_prefix('^') {
            ("^", rest)
        } else if let Some(rest) = token.strip_prefix('~') {
            ("~", rest)
        } else {
            (">=", token)
        };

        let Some(target) = parse_semver(ver_raw.trim()) else {
            return false;
        };

        let matched = match op {
            ">=" => installed.cmp_precedence(&target) != Ordering::Less,
            ">" => installed.cmp_precedence(&target) == Ordering::Greater,
            "<=" => installed.cmp_precedence(&target) != Ordering::Greater,
            "<" => installed.cmp_precedence(&target) == Ordering::Less,
            "=" => installed.cmp_precedence(&target) == Ordering::Equal,
            "^" => {
                if installed.cmp_precedence(&target) == Ordering::Less {
                    false
                } else {
                    let upper = if target.major > 0 {
                        Version::new(target.major + 1, 0, 0)
                    } else if target.minor > 0 {
                        Version::new(0, target.minor + 1, 0)
                    } else {
                        Version::new(0, 0, target.patch + 1)
                    };
                    installed.cmp_precedence(&upper) == Ordering::Less
                }
            }
            "~" => {
                if installed.cmp_precedence(&target) == Ordering::Less {
                    false
                } else {
                    let upper = Version::new(target.major, target.minor + 1, 0);
                    installed.cmp_precedence(&upper) == Ordering::Less
                }
            }
            _ => false,
        };
        if !matched {
            return false;
        }
    }

    true
}

/// 构造跨仓冻结的 Ed25519 规范签名原文（UTF-8，LF 行尾，尾随 LF）。
pub fn canonical_wallet_bundle_signing_payload(
    version: &str,
    sha256_hex: &str,
    size: usize,
) -> String {
    format!(
        "token-matrix-orca-wallet-bundle-v1\nversion={version}\nsha256={sha256_hex}\nsize={size}\n"
    )
}

fn verify_wallet_bundle_signature_with_keys(
    keys: &[(&str, &str)],
    key_id: &str,
    signature_b64: &str,
    version: &str,
    sha256_hex: &str,
    size: usize,
) -> Result<(), String> {
    if !is_strict_stable_semver(version) {
        return Err(format!("签名校验失败：版本号不符合严格 SemVer ({version})"));
    }
    if !is_lowercase_sha256_hex(sha256_hex) {
        return Err("签名校验失败：sha256 格式非法".into());
    }
    let (_, pk_hex) = keys
        .iter()
        .find(|(id, _)| *id == key_id)
        .ok_or_else(|| format!("签名校验失败：未知的签名密钥标识 ({key_id})"))?;
    let pk_bytes = decode_hex_32(pk_hex).map_err(|e| format!("固定公钥格式错误: {e}"))?;
    let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
        .map_err(|e| format!("初始化 Ed25519 公钥失败: {e}"))?;

    let sig_vec = decode_strict_base64(signature_b64.trim())
        .map_err(|e| format!("签名 base64 格式非法: {e}"))?;
    let sig_bytes: [u8; 64] = sig_vec
        .try_into()
        .map_err(|_| "签名长度错误（必须为 64 字节 Ed25519 原始签名）".to_owned())?;
    let signature = Signature::from_bytes(&sig_bytes);

    let payload = canonical_wallet_bundle_signing_payload(version, sha256_hex, size);
    verifying_key
        .verify_strict(payload.as_bytes(), &signature)
        .map_err(|e| format!("Ed25519 严格验签失败: {e}"))
}

/// 使用内置固定公钥（`k1`）执行 `ed25519_dalek::VerifyingKey::verify_strict` 严格验签。
pub fn verify_wallet_bundle_signature(
    key_id: &str,
    signature_b64: &str,
    version: &str,
    sha256_hex: &str,
    size: usize,
) -> Result<(), String> {
    verify_wallet_bundle_signature_with_keys(
        TRUSTED_WALLET_RELEASE_KEYS,
        key_id,
        signature_b64,
        version,
        sha256_hex,
        size,
    )
}

/// 严格校验 `.bundle.json.gz` 内文件路径是否满足跨仓结构白名单（Contract §2）。
pub fn is_allowed_wallet_bundle_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains("..")
    {
        return false;
    }
    if path == "orca-plugin.json" || path == "tsconfig.json" {
        return true;
    }

    let segments: Vec<&str> = path.split('/').collect();
    // (?:src|assets)/seg1(/seg2)?(/seg3)? => 共 2..=4 段
    if !(2..=4).contains(&segments.len()) {
        return false;
    }
    if segments[0] != "src" && segments[0] != "assets" {
        return false;
    }

    for &seg in &segments[1..] {
        if seg.is_empty() || seg.starts_with('.') {
            return false;
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return false;
        }
        let lower_seg = seg.to_ascii_lowercase();
        if FORBIDDEN_JS_PROTOTYPE_SEGMENTS.contains(&lower_seg.as_str()) {
            return false;
        }
        let stem = lower_seg.split('.').next().unwrap_or("");
        if WINDOWS_RESERVED_DEVICE_NAMES.contains(&stem) {
            return false;
        }
    }

    let last = *segments.last().unwrap();
    ALLOWED_BUNDLE_SUBDIR_EXTS
        .iter()
        .any(|ext| last.ends_with(ext) && last.len() > ext.len())
}

fn is_non_empty_json_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::String(s) => !s.trim().is_empty(),
        Value::Bool(b) => *b,
        Value::Number(_) => true,
    }
}

fn parse_and_verify_wallet_bundle_with_keys(
    compressed_bytes: &[u8],
    expected_version: &str,
    expected_sha256: &str,
    key_id: &str,
    signature_b64: &str,
    keys: &[(&str, &str)],
) -> Result<VerifiedWalletBundle, String> {
    if compressed_bytes.is_empty() || compressed_bytes.len() > WALLET_BUNDLE_MAX_WIRE_BYTES {
        return Err(format!(
            "钱包插件包体积非法（{} bytes，上限 {} bytes）",
            compressed_bytes.len(),
            WALLET_BUNDLE_MAX_WIRE_BYTES
        ));
    }
    if !is_strict_stable_semver(expected_version) {
        return Err(format!("预期版本号非法: {expected_version}"));
    }
    if !is_lowercase_sha256_hex(expected_sha256) {
        return Err("预期 sha256 格式非法".into());
    }

    let actual_sha256 = sha256_hex(compressed_bytes);
    if actual_sha256 != expected_sha256 {
        return Err(format!(
            "钱包插件包 SHA-256 校验不匹配（actual={actual_sha256}, expected={expected_sha256}）"
        ));
    }

    verify_wallet_bundle_signature_with_keys(
        keys,
        key_id,
        signature_b64,
        expected_version,
        expected_sha256,
        compressed_bytes.len(),
    )?;

    // 有界流式解压（Contract §2：GzDecoder::new(...).take(2 MiB + 1)）
    let decoder = GzDecoder::new(compressed_bytes);
    let mut limited = decoder.take((WALLET_BUNDLE_MAX_UNCOMPRESSED_BYTES + 1) as u64);
    let mut json_bytes = Vec::new();
    limited
        .read_to_end(&mut json_bytes)
        .map_err(|e| format!("解压钱包插件包失败: {e}"))?;
    if json_bytes.len() > WALLET_BUNDLE_MAX_UNCOMPRESSED_BYTES {
        return Err("解压后钱包插件 JSON 体积超过 2 MiB 安全上限".into());
    }

    let doc: Value =
        serde_json::from_slice(&json_bytes).map_err(|e| format!("解析钱包插件包 JSON 失败: {e}"))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| "钱包插件包根节点必须为 JSON 对象".to_owned())?;

    if obj.get("schemaVersion").and_then(Value::as_u64) != Some(1) {
        return Err("钱包插件包 schemaVersion 不为 1".into());
    }
    if obj.get("pluginId").and_then(Value::as_str) != Some("wallet") {
        return Err("钱包插件包 pluginId 不为 wallet".into());
    }
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| "钱包插件包缺少 version 字段".to_owned())?;
    if !is_strict_stable_semver(version) || version != expected_version {
        return Err(format!(
            "钱包插件包内版本不匹配（bundle={version}, expected={expected_version}）"
        ));
    }
    let min_orca_raw = obj
        .get("minOrca")
        .and_then(Value::as_str)
        .ok_or_else(|| "钱包插件包缺少 minOrca 字段".to_owned())?;
    let min_orca = normalize_strict_min_orca(min_orca_raw)?;
    let published_at = obj
        .get("publishedAt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();

    let files_arr = obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "钱包插件包 files 必须为非空数组".to_owned())?;
    if files_arr.is_empty() || files_arr.len() > WALLET_BUNDLE_MAX_FILES {
        return Err(format!(
            "钱包插件包文件数超出白名单范围（{}，允许 1..={}）",
            files_arr.len(),
            WALLET_BUNDLE_MAX_FILES
        ));
    }

    let mut seen_lower = HashSet::with_capacity(files_arr.len());
    let mut total_decoded_bytes: usize = 0;
    let mut decoded_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(files_arr.len());
    let mut file_index: HashMap<String, usize> = HashMap::with_capacity(files_arr.len());

    for entry in files_arr {
        let entry_obj = entry
            .as_object()
            .ok_or_else(|| "钱包插件包 files 元素必须为对象".to_owned())?;
        let rel_path = entry_obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "钱包插件包文件条目缺少 path".to_owned())?;
        if !is_allowed_wallet_bundle_path(rel_path) {
            return Err(format!("拦截到白名单之外的插件文件路径: {rel_path}"));
        }
        let lower_path = rel_path.to_ascii_lowercase();
        if !seen_lower.insert(lower_path) {
            return Err(format!("拦截到大小写冲突的重复文件路径: {rel_path}"));
        }

        let declared_size = entry_obj
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("文件 {rel_path} 缺少有效 size 字段"))?;
        if declared_size > WALLET_BUNDLE_MAX_SINGLE_FILE_BYTES as u64 {
            return Err(format!(
                "文件 {rel_path} 超过单文件 512 KiB 上限（{declared_size} bytes）"
            ));
        }

        let declared_sha256 = entry_obj
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("文件 {rel_path} 缺少 sha256 字段"))?;
        if !is_lowercase_sha256_hex(declared_sha256) {
            return Err(format!("文件 {rel_path} 的 sha256 格式非法"));
        }

        let b64 = entry_obj
            .get("base64")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("文件 {rel_path} 缺少 base64 内容"))?;
        let decoded = decode_strict_base64(b64)
            .map_err(|e| format!("文件 {rel_path} base64 校验失败: {e}"))?;
        if decoded.len() as u64 != declared_size {
            return Err(format!(
                "文件 {rel_path} 解码长度不匹配（actual={}, declared={declared_size}）",
                decoded.len()
            ));
        }
        if decoded.len() > WALLET_BUNDLE_MAX_SINGLE_FILE_BYTES {
            return Err(format!("文件 {rel_path} 超过单文件 512 KiB 上限"));
        }
        total_decoded_bytes = total_decoded_bytes.saturating_add(decoded.len());
        if total_decoded_bytes > WALLET_BUNDLE_MAX_TOTAL_DECODED_BYTES {
            return Err("钱包插件包所有解码文件总大小超过 1 MiB 上限".into());
        }

        let actual_file_sha = sha256_hex(&decoded);
        if actual_file_sha != declared_sha256 {
            return Err(format!("文件 {rel_path} 内容 SHA-256 校验失败"));
        }

        if rel_path.to_ascii_lowercase().ends_with(".png")
            && (decoded.len() < PNG_MAGIC.len() || &decoded[..PNG_MAGIC.len()] != PNG_MAGIC)
        {
            return Err(format!("PNG 文件 {rel_path} 缺少合法 PNG 魔数头"));
        }

        let idx = decoded_files.len();
        decoded_files.push((rel_path.to_owned(), decoded));
        file_index.insert(rel_path.to_owned(), idx);
    }

    // 校验必需文件 orca-plugin.json（拒绝 UTF-8 BOM）及其语义安全约束
    let manifest_idx = *file_index
        .get("orca-plugin.json")
        .ok_or_else(|| "钱包插件包缺少必需文件 orca-plugin.json".to_owned())?;
    let manifest_bytes = &decoded_files[manifest_idx].1;
    if manifest_bytes.starts_with(UTF8_BOM) {
        return Err("orca-plugin.json 不允许包含 UTF-8 BOM".into());
    }
    let manifest: Value = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("解析包内 orca-plugin.json 失败: {e}"))?;
    let manifest_obj = manifest
        .as_object()
        .ok_or_else(|| "orca-plugin.json 必须为 JSON 对象".to_owned())?;

    if manifest_obj.get("manifestVersion").and_then(Value::as_u64) != Some(2) {
        return Err("orca-plugin.json manifestVersion 必须为 2".into());
    }
    if manifest_obj.get("id").and_then(Value::as_str) != Some("wallet") {
        return Err("orca-plugin.json id 必须为 wallet".into());
    }
    if manifest_obj.get("version").and_then(Value::as_str) != Some(expected_version) {
        return Err("orca-plugin.json version 与预期版本不一致".into());
    }
    if manifest_obj.get("execution").and_then(Value::as_str) != Some("trusted-worker") {
        return Err("orca-plugin.json execution 必须为 trusted-worker".into());
    }
    let main_entry = manifest_obj
        .get("main")
        .and_then(Value::as_str)
        .ok_or_else(|| "orca-plugin.json 缺少 main 入口".to_owned())?;
    if main_entry != "src/worker.ts" {
        return Err(format!("orca-plugin.json main 必须为 src/worker.ts（actual={main_entry}）"));
    }
    let worker_idx = *file_index
        .get(main_entry)
        .ok_or_else(|| format!("钱包插件包缺少主入口文件 {main_entry}"))?;

    let caps = manifest_obj
        .get("capabilities")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "orca-plugin.json 缺少非空 capabilities 白名单声明".to_owned())?;
    for cap in caps {
        let kind = cap
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "orca-plugin.json capabilities 条目缺少 kind 字段".to_owned())?;
        if !ALLOWED_PLUGIN_CAPABILITIES.contains(&kind) {
            return Err(format!("拦截到越权插件能力声明: {kind}"));
        }
    }

    if let Some(icon_val) = manifest_obj.get("icon") {
        if !icon_val.is_null() {
            let icon_path = icon_val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "orca-plugin.json icon 字段格式非法".to_owned())?;
            if !file_index.contains_key(icon_path) {
                return Err(format!("钱包插件包缺少 manifest.icon 声明的文件: {icon_path}"));
            }
        }
    }

    if let Some(contributes_val) = manifest_obj.get("contributes") {
        if !contributes_val.is_null() {
            let contributes = contributes_val
                .as_object()
                .ok_or_else(|| "orca-plugin.json contributes 必须为对象".to_owned())?;
            for &forbidden in FORBIDDEN_CONTRIBUTES_KEYS {
                if let Some(v) = contributes.get(forbidden) {
                    if is_non_empty_json_value(v) {
                        return Err(format!(
                            "拦截到禁止的 contributes.{forbidden} 权限扩张声明"
                        ));
                    }
                }
            }
            if let Some(commands_val) = contributes.get("commands") {
                if !commands_val.is_null() {
                    let cmds = commands_val
                        .as_array()
                        .ok_or_else(|| "contributes.commands 必须为数组".to_owned())?;
                    for cmd in cmds {
                        if let Some(replaces) = cmd.get("replaces") {
                            if is_non_empty_json_value(replaces) {
                                return Err("拦截到禁止的 command.replaces 劫持声明".into());
                            }
                        }
                    }
                }
            }
            if let Some(panels_val) = contributes.get("panels") {
                if !panels_val.is_null() {
                    let panels = panels_val
                        .as_array()
                        .ok_or_else(|| "contributes.panels 必须为数组".to_owned())?;
                    for panel in panels {
                        let entry_path = panel
                            .get("entry")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| "contributes.panels 条目缺少 entry".to_owned())?;
                        if !file_index.contains_key(entry_path) {
                            return Err(format!(
                                "钱包插件包缺少 panel 入口文件: {entry_path}"
                            ));
                        }
                    }
                }
            }
        }
    }

    // 三方版本联动锁定：src/worker.ts 必须包含 `const PLUGIN_VERSION = "<ver>";`
    let worker_src = std::str::from_utf8(&decoded_files[worker_idx].1)
        .map_err(|_| "src/worker.ts 不是合法 UTF-8 文本".to_owned())?;
    let expected_const = format!("const PLUGIN_VERSION = \"{expected_version}\";");
    if !worker_src.contains(&expected_const) {
        return Err(format!(
            "src/worker.ts 缺少匹配的版本常量声明 ({expected_const})"
        ));
    }

    Ok(VerifiedWalletBundle {
        version: version.to_owned(),
        min_orca,
        published_at,
        files: decoded_files,
    })
}

/// 校验并解包 COS/GitHub 下载的 `.bundle.json.gz`（使用固定公钥 `k1`）。
pub fn parse_and_verify_wallet_bundle(
    compressed_bytes: &[u8],
    expected_version: &str,
    expected_sha256: &str,
    key_id: &str,
    signature_b64: &str,
) -> Result<VerifiedWalletBundle, String> {
    parse_and_verify_wallet_bundle_with_keys(
        compressed_bytes,
        expected_version,
        expected_sha256,
        key_id,
        signature_b64,
        TRUSTED_WALLET_RELEASE_KEYS,
    )
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

fn is_loopback_site_root(site_root: &str) -> bool {
    reqwest::Url::parse(site_root.trim())
        .ok()
        .is_some_and(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some_and(is_loopback_host)
        })
}

fn is_domestic_wallet_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "token-matrix.com"
        || lower.ends_with(".token-matrix.com")
        || lower.ends_with(".myqcloud.com")
        || lower.ends_with(".aliyuncs.com")
        || is_loopback_host(&lower)
}

fn has_proxy_env() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .iter()
    .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()))
}

/// 校验钱包插件清单与 `.bundle.json.gz` 下载/重定向目标 URL：
/// - 生产模式强制 HTTPS + 严格主机白名单（官网、COS/OSS/S3/R2/CloudFront、`github.com/jasonmao-msj/token-matrix-orca-wallet/releases/...`、`*.githubusercontent.com`）；
/// - 回环测试模式（`site_root` 为 `127.0.0.1`/`localhost`）放行本地回环 Mock 重定向。
pub fn is_trusted_wallet_bundle_url(
    url: &reqwest::Url,
    site_root: &str,
    allow_loopback: bool,
) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let path = url.path();
    if path.contains('\\') || path.split('/').any(|seg| seg == "..") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();

    if allow_loopback && is_loopback_host(&lower) {
        return matches!(url.scheme(), "http" | "https");
    }

    if url.scheme() != "https" {
        return false;
    }

    // 限制 github.com 仅允许官方钱包插件仓 releases 路径（比通用 is_trusted_binary_redirect_url 更严格）
    if lower == "github.com" {
        return path.starts_with("/jasonmao-msj/token-matrix-orca-wallet/releases/");
    }

    if lower.ends_with(".githubusercontent.com") {
        return true;
    }

    if let Ok(site) = reqwest::Url::parse(site_root.trim()) {
        if site
            .host_str()
            .is_some_and(|sh| sh.eq_ignore_ascii_case(&lower))
        {
            return true;
        }
    }

    lower == "token-matrix.com"
        || lower.ends_with(".token-matrix.com")
        || lower.ends_with(".myqcloud.com")
        || lower.ends_with(".aliyuncs.com")
        || lower.ends_with(".cloudfront.net")
        || lower.ends_with(".amazonaws.com")
        || lower.ends_with(".r2.cloudflarestorage.com")
}

fn build_wallet_http_client(no_proxy: bool) -> Result<Client, String> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(WALLET_HTTP_CONNECT_TIMEOUT)
        .timeout(WALLET_HTTP_TOTAL_TIMEOUT)
        .user_agent(concat!("matrix-setup/", env!("CARGO_PKG_VERSION")));
    if no_proxy {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化钱包插件下载客户端失败: {e}"))
}

async fn send_get_domestic_direct_first(
    url: &reqwest::Url,
    allow_loopback: bool,
    direct_client: &Client,
    proxy_client: &Client,
) -> Result<reqwest::Response, String> {
    // 绝不发 HEAD，绝不附带 Authorization 头
    let domestic = is_domestic_wallet_host(url);
    let proxy_env = has_proxy_env();

    let clients: Vec<&Client> = if allow_loopback && is_loopback_host(url.host_str().unwrap_or("")) {
        vec![direct_client]
    } else if domestic && proxy_env {
        // 国内域名优先直连（绕过坏本地代理），失败再回退系统代理（兼容企业强制代理）
        vec![direct_client, proxy_client]
    } else if domestic {
        vec![proxy_client, direct_client]
    } else {
        vec![proxy_client]
    };

    let mut last_err = String::new();
    for (idx, cli) in clients.iter().enumerate() {
        match cli.get(url.clone()).send().await {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                last_err = format!("{err}");
                if idx + 1 < clients.len() {
                    continue;
                }
            }
        }
    }
    Err(format!("请求 {url} 失败: {last_err}"))
}

async fn fetch_url_bounded_with_redirects(
    initial_url: &str,
    site_root: &str,
    allow_loopback: bool,
    max_bytes: usize,
    direct_client: &Client,
    proxy_client: &Client,
) -> Result<Vec<u8>, String> {
    let mut current_url =
        reqwest::Url::parse(initial_url.trim()).map_err(|e| format!("无效下载地址: {e}"))?;

    for hop in 0..=WALLET_HTTP_MAX_REDIRECTS {
        if !is_trusted_wallet_bundle_url(&current_url, site_root, allow_loopback) {
            return Err(format!(
                "安全拦截：拒绝访问白名单之外的钱包插件地址 ({})",
                current_url.host_str().unwrap_or("<unknown>")
            ));
        }
        validate_host_ips_not_private(current_url.as_str(), allow_loopback).await?;

        let mut resp =
            send_get_domestic_direct_first(&current_url, allow_loopback, direct_client, proxy_client)
                .await?;
        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop >= WALLET_HTTP_MAX_REDIRECTS {
                return Err(format!(
                    "重定向次数超过安全上限 ({WALLET_HTTP_MAX_REDIRECTS} 跳)"
                ));
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "重定向响应缺少 Location 头".to_owned())?;
            current_url = current_url
                .join(location)
                .map_err(|e| format!("解析重定向地址失败: {e}"))?;
            continue;
        }

        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }

        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("读取响应流失败: {e}"))?
        {
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!("响应流体积超过安全上限 ({max_bytes} bytes)"));
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(body);
    }

    Err("重定向循环终止".into())
}

/// 联机时优先向 `site_root` 的 `/api/downloads/orca-wallet/latest` 拉取并验签最新 COS 钱包插件包：
/// - `BundleMode::Offline` 或 `site_root` 为空时直接跳过返回 `None`；
/// - 严格执行防降级（远端版本 <= 本地已有或内嵌版本时跳过下载）、`minOrca` 兼容性校验、
///   手动 3 跳重定向白名单 + DNS IP 防 SSRF、Ed25519 验签与结构白名单校验；
/// - 任何错误均记录脱敏日志并返回 `None`，由调用方无感回退至内嵌副本。
pub async fn fetch_latest_cos_wallet_bundle(
    site_root: &str,
    installed_orca_version: Option<&str>,
    bundle_mode: BundleMode,
    existing_current_version: Option<&str>,
    api_key: &str,
    log: &Diagnostics,
) -> Option<VerifiedWalletBundle> {
    fetch_latest_cos_wallet_bundle_with_keys(
        site_root,
        installed_orca_version,
        bundle_mode,
        existing_current_version,
        api_key,
        log,
        TRUSTED_WALLET_RELEASE_KEYS,
    )
    .await
}

async fn fetch_latest_cos_wallet_bundle_with_keys(
    site_root: &str,
    installed_orca_version: Option<&str>,
    bundle_mode: BundleMode,
    existing_current_version: Option<&str>,
    api_key: &str,
    log: &Diagnostics,
    keys: &[(&str, &str)],
) -> Option<VerifiedWalletBundle> {
    if bundle_mode == BundleMode::Offline {
        return None;
    }
    let clean_root = site_root.trim().trim_end_matches('/');
    if clean_root.is_empty() {
        return None;
    }

    let allow_loopback = is_loopback_site_root(clean_root);
    let direct_client = match build_wallet_http_client(true) {
        Ok(c) => c,
        Err(err) => {
            log.write_stage("INFO", "orca.plugin", err, Some(api_key));
            return None;
        }
    };
    let proxy_client = match build_wallet_http_client(false) {
        Ok(c) => c,
        Err(err) => {
            log.write_stage("INFO", "orca.plugin", err, Some(api_key));
            return None;
        }
    };

    let latest_url = format!("{clean_root}/api/downloads/orca-wallet/latest");
    let latest_bytes = match fetch_url_bounded_with_redirects(
        &latest_url,
        clean_root,
        allow_loopback,
        WALLET_LATEST_JSON_MAX_BYTES,
        &direct_client,
        &proxy_client,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("查询远端 COS 钱包插件清单未命中，将使用内置离线副本: {err}"),
                Some(api_key),
            );
            return None;
        }
    };

    let remote: RemoteWalletLatestResponse = match serde_json::from_slice(&latest_bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            log.write_stage(
                "WARN",
                "orca.plugin",
                format!("解析远端钱包插件清单 JSON 失败，回退内置离线副本: {err}"),
                Some(api_key),
            );
            return None;
        }
    };

    if !is_strict_stable_semver(&remote.version) {
        log.write_stage(
            "WARN",
            "orca.plugin",
            format!(
                "远端钱包插件版本号不符合严格 SemVer ({})，回退内置离线副本",
                remote.version
            ),
            Some(api_key),
        );
        return None;
    }

    // 防降级与无意义下载拦截：仅当远端版本严格大于内嵌版本且大于本地已有健康 current/ 版本时才下载
    let remote_ver = parse_semver(&remote.version)?;
    if let Some(embedded_ver) = parse_semver(EMBEDDED_WALLET_PLUGIN_VERSION) {
        if remote_ver.cmp_precedence(&embedded_ver) != Ordering::Greater {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!(
                    "远端钱包插件 v{} 未高于内置版本 v{}，直接使用本地版本",
                    remote.version, EMBEDDED_WALLET_PLUGIN_VERSION
                ),
                Some(api_key),
            );
            return None;
        }
    }
    if let Some(existing) = existing_current_version.and_then(parse_semver) {
        if remote_ver.cmp_precedence(&existing) != Ordering::Greater {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!(
                    "本地已存在更新或同版本健康钱包插件 v{existing}，跳过远端 v{} 下载",
                    remote.version
                ),
                Some(api_key),
            );
            return None;
        }
    }

    // 核验本机 Orca 版本是否满足 remote.min_orca
    let normalized_min_orca = match normalize_strict_min_orca(&remote.min_orca) {
        Ok(v) => v,
        Err(err) => {
            log.write_stage(
                "WARN",
                "orca.plugin",
                format!("远端钱包插件 minOrca 校验失败，回退内置离线副本: {err}"),
                Some(api_key),
            );
            return None;
        }
    };
    if let Some(installed_ver) = installed_orca_version {
        if !orca_version_satisfies_min(installed_ver, &remote.min_orca) {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!(
                    "远端钱包插件 v{} 需要 Orca >= {normalized_min_orca}，当前本机 Orca 为 {installed_ver}，回退内置离线副本",
                    remote.version
                ),
                Some(api_key),
            );
            return None;
        }
    } else if let (Some(req), Some(embedded_floor)) = (
        parse_semver(&normalized_min_orca),
        parse_semver(EMBEDDED_MIN_ORCA_VERSION),
    ) {
        if req.cmp_precedence(&embedded_floor) == Ordering::Greater {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!(
                    "无法确认本机 Orca 版本且远端钱包插件 v{} 要求 Orca >= {normalized_min_orca}，安全回退内置离线副本",
                    remote.version
                ),
                Some(api_key),
            );
            return None;
        }
    }

    if remote.size == 0 || remote.size > WALLET_BUNDLE_MAX_WIRE_BYTES as u64 {
        log.write_stage(
            "WARN",
            "orca.plugin",
            format!(
                "远端钱包插件包声明体积超出上限 ({} bytes)，回退内置离线副本",
                remote.size
            ),
            Some(api_key),
        );
        return None;
    }

    // 先对元数据的 Ed25519 签名做零字节预验签，避免下载篡改载荷
    if let Err(err) = verify_wallet_bundle_signature_with_keys(
        keys,
        &remote.signature_key_id,
        &remote.signature,
        &remote.version,
        &remote.sha256,
        remote.size as usize,
    ) {
        log.write_stage(
            "WARN",
            "orca.plugin",
            format!("远端钱包插件清单 Ed25519 预验签失败，回退内置离线副本: {err}"),
            Some(api_key),
        );
        return None;
    }

    // 按 downloadUrls 优先顺序（主源 COS 网关 -> GitHub 兜底）收集去重下载地址
    let mut candidate_urls: Vec<String> = Vec::new();
    for u in &remote.download_urls {
        let trimmed = u.trim();
        if !trimmed.is_empty() && !candidate_urls.iter().any(|x| x == trimmed) {
            candidate_urls.push(trimmed.to_owned());
        }
    }
    let primary = remote.download_url.trim();
    if !primary.is_empty() && !candidate_urls.iter().any(|x| x == primary) {
        candidate_urls.insert(0, primary.to_owned());
    }
    if candidate_urls.is_empty() {
        log.write_stage(
            "WARN",
            "orca.plugin",
            "远端钱包插件清单缺少可用 downloadUrls，回退内置离线副本",
            Some(api_key),
        );
        return None;
    }

    for url in &candidate_urls {
        let bytes = match fetch_url_bounded_with_redirects(
            url,
            clean_root,
            allow_loopback,
            WALLET_BUNDLE_MAX_WIRE_BYTES,
            &direct_client,
            &proxy_client,
        )
        .await
        {
            Ok(b) => b,
            Err(err) => {
                log.write_stage(
                    "INFO",
                    "orca.plugin",
                    format!("拉取远端钱包插件包失败（尝试下一源）: {err}"),
                    Some(api_key),
                );
                continue;
            }
        };

        if bytes.len() as u64 != remote.size {
            log.write_stage(
                "WARN",
                "orca.plugin",
                format!(
                    "远端钱包插件包字节数不匹配（actual={}, expected={}），尝试下一源",
                    bytes.len(),
                    remote.size
                ),
                Some(api_key),
            );
            continue;
        }

        match parse_and_verify_wallet_bundle_with_keys(
            &bytes,
            &remote.version,
            &remote.sha256,
            &remote.signature_key_id,
            &remote.signature,
            keys,
        ) {
            Ok(bundle) => {
                // 纵深防御：二次校验包内 minOrca，防止外层清单与内层包不一致
                if let Some(installed_ver) = installed_orca_version {
                    if !orca_version_satisfies_min(installed_ver, &bundle.min_orca) {
                        log.write_stage(
                            "WARN",
                            "orca.plugin",
                            format!(
                                "钱包插件包内 minOrca ({}) 与本机 Orca ({installed_ver}) 不兼容，回退内置离线副本",
                                bundle.min_orca
                            ),
                            Some(api_key),
                        );
                        return None;
                    }
                }
                log.write_stage(
                    "INFO",
                    "orca.plugin",
                    format!(
                        "已通过 Ed25519 验签并拉取远端 COS 钱包插件 v{}（{} 文件）",
                        bundle.version,
                        bundle.files.len()
                    ),
                    Some(api_key),
                );
                return Some(bundle);
            }
            Err(err) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("远端钱包插件包校验未通过（尝试下一源）: {err}"),
                    Some(api_key),
                );
            }
        }
    }

    log.write_stage(
        "INFO",
        "orca.plugin",
        "所有远端钱包插件源均未通过下载或校验，自动回退内置离线副本",
        Some(api_key),
    );
    None
}

fn normalize_path_for_compare(raw: &str) -> String {
    let trimmed = raw.trim().strip_prefix("file://").unwrap_or(raw.trim());
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced.trim_end_matches('/');
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped.to_owned()
    }
}

/// 返回 `~/.token-matrix/orca-wallet-handoff.json` 路径。
pub fn handoff_file_path(home: &Path) -> PathBuf {
    home.join(".token-matrix").join("orca-wallet-handoff.json")
}

/// 主动移除 `~/.token-matrix/orca-wallet-handoff.json`（退出登录或切换账号时防跨账号残留）。
pub fn remove_handoff_file(home: &Path) {
    let _ = std::fs::remove_file(handoff_file_path(home));
}

fn embedded_plugin_base_dir(home: &Path) -> PathBuf {
    home.join(".token-matrix").join("orca-wallet-plugin")
}

/// 返回 `~/.token-matrix/orca-wallet-plugin/current` 稳定插件目录。
pub fn embedded_plugin_dir_path(home: &Path) -> PathBuf {
    embedded_plugin_base_dir(home).join("current")
}

fn is_reparse_point_meta(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// 使用 `symlink_metadata` (`lstat`) 拦截符号链接与 Windows 重解析点/联接点（Contract §5）。
fn ensure_not_symlink_or_reparse(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_reparse_point_meta(&meta) {
                return Err(format!(
                    "安全拦截：检测到符号链接或重解析点 ({})",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("检查路径元数据失败 ({}): {e}", path.display())),
    }
}

fn set_unix_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

fn ensure_secure_plugin_ancestors(home: &Path) -> Result<(PathBuf, PathBuf), String> {
    let tm_dir = home.join(".token-matrix");
    let base_dir = embedded_plugin_base_dir(home);
    let current_dir = embedded_plugin_dir_path(home);

    ensure_not_symlink_or_reparse(&tm_dir)?;
    ensure_not_symlink_or_reparse(&base_dir)?;
    ensure_not_symlink_or_reparse(&current_dir)?;

    std::fs::create_dir_all(&tm_dir).map_err(|e| format!("创建目录 {} 失败: {e}", tm_dir.display()))?;
    ensure_not_symlink_or_reparse(&tm_dir)?;
    set_unix_mode(&tm_dir, 0o700);

    std::fs::create_dir_all(&base_dir)
        .map_err(|e| format!("创建插件根目录 {} 失败: {e}", base_dir.display()))?;
    ensure_not_symlink_or_reparse(&base_dir)?;
    set_unix_mode(&base_dir, 0o700);

    ensure_not_symlink_or_reparse(&current_dir)?;
    Ok((base_dir, current_dir))
}

struct UpdateLockGuard {
    path: PathBuf,
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn is_lock_file_stale(lock_path: &Path, stale_ms: u64) -> bool {
    let now = now_epoch_ms();
    if let Ok(raw) = std::fs::read_to_string(lock_path) {
        if let Ok(meta) = serde_json::from_str::<UpdateLockMetadata>(&raw) {
            return now.saturating_sub(meta.started_at_ms) > stale_ms;
        }
    }
    if let Ok(fs_meta) = std::fs::symlink_metadata(lock_path) {
        if let Ok(modified) = fs_meta.modified() {
            if let Ok(age) = SystemTime::now().duration_since(modified) {
                return age.as_millis() as u64 > stale_ms;
            }
        }
    }
    false
}

fn acquire_update_lock_with_stale_ms(base_dir: &Path, stale_ms: u64) -> Result<UpdateLockGuard, String> {
    let lock_path = base_dir.join(".update.lock");
    for _attempt in 0..3 {
        ensure_not_symlink_or_reparse(&lock_path)?;
        let open_res = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&lock_path)
            }
            #[cfg(not(unix))]
            {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
            }
        };

        match open_res {
            Ok(mut file) => {
                let payload = UpdateLockMetadata {
                    pid: std::process::id(),
                    owner: "installer".to_owned(),
                    started_at_ms: now_epoch_ms(),
                };
                let bytes = serde_json::to_vec(&payload)
                    .map_err(|e| format!("序列化更新锁元数据失败: {e}"))?;
                if let Err(e) = file.write_all(&bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(&lock_path);
                    return Err(format!("写入更新锁失败: {e}"));
                }
                let _ = file.sync_all();
                set_unix_mode(&lock_path, 0o600);
                return Ok(UpdateLockGuard { path: lock_path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_lock_file_stale(&lock_path, stale_ms) {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return Err("检测到其他进程正在更新 Orca 钱包插件目录（.update.lock 活跃）".into());
            }
            Err(e) => {
                return Err(format!("创建更新锁 {} 失败: {e}", lock_path.display()));
            }
        }
    }
    Err("竞争获取 Orca 钱包插件更新锁失败".into())
}

fn is_retryable_rename_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    match err.raw_os_error() {
        // Windows: ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33), ERROR_DIR_NOT_EMPTY (145)
        // Unix: EPERM (1), EACCES (13), EBUSY (16)
        Some(1 | 5 | 13 | 16 | 32 | 33 | 145) => true,
        _ => false,
    }
}

fn rename_with_retry(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !is_retryable_rename_error(&first_err) {
                return Err(first_err);
            }
            let mut last_err = first_err;
            for &delay_ms in WINDOWS_RENAME_BACKOFF_MS {
                std::thread::sleep(Duration::from_millis(delay_ms));
                match std::fs::rename(from, to) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        if !is_retryable_rename_error(&e) {
                            return Err(e);
                        }
                        last_err = e;
                    }
                }
            }
            Err(last_err)
        }
    }
}

fn sweep_stale_temp_plugin_dirs(base_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(base_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(".staging-") && !name.starts_with(".backup-") {
            continue;
        }
        let path = entry.path();
        if ensure_not_symlink_or_reparse(&path).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if let Ok(age) = now.duration_since(modified) {
            if age > STALE_TEMP_DIR_MAX_AGE {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// 清理历史版本子目录（如 `v1.0.0`、`v1.1.0`），保留稳定 `current/` 目录。
/// 严格使用 `entry.file_type()` + 重解析点校验，绝不跟随符号链接。
fn cleanup_legacy_embedded_plugin_dirs(home: &Path) {
    let base = embedded_plugin_base_dir(home);
    let Ok(entries) = std::fs::read_dir(&base) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name == "current" {
            continue;
        }
        let is_legacy_version_dir = name
            .strip_prefix('v')
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()));
        if is_legacy_version_dir {
            let path = entry.path();
            if ensure_not_symlink_or_reparse(&path).is_ok() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// 检查现有 `current/` 目录是否完整健康，并返回其经过核验的严格 SemVer 版本号。
/// 若 `current/` 缺失、为符号链接/重解析点、`orca-plugin.json` 损坏/含 BOM、缺少声明的入口文件或
/// `src/worker.ts` 中的 `PLUGIN_VERSION` 与清单不匹配，一律返回 `None`（允许修复覆盖）。
pub fn inspect_intact_current_plugin_version(current_dir: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(current_dir).ok()?;
    if meta.file_type().is_symlink() || is_reparse_point_meta(&meta) || !meta.is_dir() {
        return None;
    }

    let manifest_path = current_dir.join("orca-plugin.json");
    let manifest_meta = std::fs::symlink_metadata(&manifest_path).ok()?;
    if manifest_meta.file_type().is_symlink()
        || is_reparse_point_meta(&manifest_meta)
        || !manifest_meta.is_file()
    {
        return None;
    }
    let manifest_bytes = std::fs::read(&manifest_path).ok()?;
    if manifest_bytes.starts_with(UTF8_BOM) {
        return None;
    }
    let manifest: Value = serde_json::from_slice(&manifest_bytes).ok()?;
    let obj = manifest.as_object()?;
    if obj.get("manifestVersion").and_then(Value::as_u64) != Some(2)
        || obj.get("id").and_then(Value::as_str) != Some("wallet")
        || obj.get("execution").and_then(Value::as_str) != Some("trusted-worker")
        || obj.get("main").and_then(Value::as_str) != Some("src/worker.ts")
    {
        return None;
    }
    let version = obj.get("version").and_then(Value::as_str)?.trim();
    if !is_strict_stable_semver(version) {
        return None;
    }

    let check_regular_file = |rel: &str| -> Option<PathBuf> {
        if !is_allowed_wallet_bundle_path(rel) {
            return None;
        }
        let full = current_dir.join(rel);
        let m = std::fs::symlink_metadata(&full).ok()?;
        if m.file_type().is_symlink() || is_reparse_point_meta(&m) || !m.is_file() {
            return None;
        }
        Some(full)
    };

    let worker_path = check_regular_file("src/worker.ts")?;
    let worker_src = std::fs::read_to_string(&worker_path).ok()?;
    let expected_const = format!("const PLUGIN_VERSION = \"{version}\";");
    if !worker_src.contains(&expected_const) {
        return None;
    }

    if let Some(icon) = obj.get("icon").and_then(Value::as_str) {
        if !icon.trim().is_empty() {
            check_regular_file(icon.trim())?;
        }
    }
    if let Some(panels) = manifest.pointer("/contributes/panels").and_then(Value::as_array) {
        for panel in panels {
            let entry = panel.get("entry").and_then(Value::as_str)?;
            check_regular_file(entry.trim())?;
        }
    }

    Some(version.to_owned())
}

fn should_overwrite_current_dir(
    existing_intact_version: Option<&str>,
    candidate_version: &str,
) -> bool {
    let Some(existing) = existing_intact_version else {
        return true;
    };
    match (parse_semver(candidate_version), parse_semver(existing)) {
        (Some(cand), Some(ex)) => cand.cmp_precedence(&ex) == Ordering::Greater,
        _ => true,
    }
}

fn write_staging_file(staging_root: &Path, rel_path: &str, bytes: &[u8]) -> Result<(), String> {
    if !is_allowed_wallet_bundle_path(rel_path) {
        return Err(format!("拒绝写入白名单之外的路径: {rel_path}"));
    }
    let dest = staging_root.join(rel_path);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建暂存子目录 {} 失败: {e}", parent.display()))?;
        set_unix_mode(parent, 0o700);
    }

    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&dest)
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&dest)
        }
    }
    .map_err(|e| format!("创建暂存文件 {} 失败: {e}", dest.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("写入暂存文件 {} 失败: {e}", dest.display()))?;
    let _ = file.sync_all();
    set_unix_mode(&dest, 0o600);
    Ok(())
}

fn stage_and_swap_plugin_dir_inner<F>(
    home: &Path,
    version: &str,
    files: &[(&str, &[u8])],
    stale_lock_ms: u64,
    step2_rename: F,
) -> Result<PathBuf, String>
where
    F: FnOnce(&Path, &Path) -> Result<(), std::io::Error>,
{
    if !is_strict_stable_semver(version) {
        return Err(format!("拒绝落盘非法版本号的插件目录: {version}"));
    }
    let (base_dir, current_dir) = ensure_secure_plugin_ancestors(home)?;
    let _lock = acquire_update_lock_with_stale_ms(&base_dir, stale_lock_ms)?;

    // 持锁后再次复核防降级，避免并发自更新被旧版本覆盖
    if let Some(existing_ver) = inspect_intact_current_plugin_version(&current_dir) {
        if let (Some(cand), Some(ex)) = (parse_semver(version), parse_semver(&existing_ver)) {
            if cand.cmp_precedence(&ex) == Ordering::Less {
                return Err(format!(
                    "防降级拦截：拒绝用旧版本 v{version} 覆盖现有健康插件目录 v{existing_ver}"
                ));
            }
        }
    }

    sweep_stale_temp_plugin_dirs(&base_dir);

    let pid = std::process::id();
    let rand8 = generate_rand8_hex();
    let staging_dir = base_dir.join(format!(".staging-{version}-{pid}-{rand8}"));
    let backup_dir = base_dir.join(format!(".backup-{pid}-{rand8}"));

    std::fs::create_dir(&staging_dir)
        .map_err(|e| format!("创建暂存目录 {} 失败: {e}", staging_dir.display()))?;
    set_unix_mode(&staging_dir, 0o700);

    for &(rel, bytes) in files {
        if let Err(err) = write_staging_file(&staging_dir, rel, bytes) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
    }

    ensure_not_symlink_or_reparse(&current_dir)?;
    let had_current = current_dir.exists();
    if had_current {
        if let Err(err) = rename_with_retry(&current_dir, &backup_dir) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(format!("原子备份旧 current/ 目录失败: {err}"));
        }
    }

    if let Err(step2_err) = step2_rename(&staging_dir, &current_dir) {
        // 强制回滚：步骤 2 失败时立即把 .backup-* 还原回 current/
        let rollback_res = if had_current {
            rename_with_retry(&backup_dir, &current_dir)
        } else {
            Ok(())
        };
        let _ = std::fs::remove_dir_all(&staging_dir);
        return match rollback_res {
            Ok(()) => Err(format!(
                "原子替换 current/ 目录失败（已回滚保留旧版）: {step2_err}"
            )),
            Err(rb_err) => Err(format!(
                "原子替换 current/ 目录失败 ({step2_err}) 且回滚异常 ({rb_err})"
            )),
        };
    }

    if had_current {
        let _ = std::fs::remove_dir_all(&backup_dir);
    }
    cleanup_legacy_embedded_plugin_dirs(home);
    Ok(current_dir)
}

/// 跨进程加锁并执行防符号链接/重解析点校验 + 同文件系统 `.staging-*` 两步原子切换 `current/` 目录（Contract §5）。
pub fn stage_and_swap_plugin_dir(
    home: &Path,
    version: &str,
    files: &[(&str, &[u8])],
) -> Result<PathBuf, String> {
    stage_and_swap_plugin_dir_inner(home, version, files, UPDATE_LOCK_STALE_MS, rename_with_retry)
}

/// 将二进制内嵌的官方钱包插件通过原子交换落盘至稳定目录 `~/.token-matrix/orca-wallet-plugin/current`
/// （严格遵守防降级保护，若现有 `current/` 完整且版本更高则保留不降级），并顺手清理历史 `v1.0.0`/`v1.1.0` 目录。
pub fn materialize_embedded_plugin_dir(home: &Path) -> Result<PathBuf, String> {
    let (_, current_dir) = ensure_secure_plugin_ancestors(home)?;
    let existing = inspect_intact_current_plugin_version(&current_dir);
    if !should_overwrite_current_dir(existing.as_deref(), EMBEDDED_WALLET_PLUGIN_VERSION) {
        cleanup_legacy_embedded_plugin_dirs(home);
        return Ok(current_dir);
    }
    stage_and_swap_plugin_dir(
        home,
        EMBEDDED_WALLET_PLUGIN_VERSION,
        EMBEDDED_WALLET_PLUGIN_FILES,
    )
}

async fn prepare_wallet_plugin_current_dir(
    home: &Path,
    site_root: &str,
    options: OrcaWalletPluginSetupOptions<'_>,
    api_key: &str,
    log: &Diagnostics,
) -> Result<StagedCurrentPlugin, String> {
    let (_, current_dir) = ensure_secure_plugin_ancestors(home)?;
    let existing = inspect_intact_current_plugin_version(&current_dir);

    if options.allow_remote_fetch && options.bundle_mode != BundleMode::Offline {
        if let Some(remote_bundle) = fetch_latest_cos_wallet_bundle(
            site_root,
            options.installed_orca_version,
            options.bundle_mode,
            existing.as_deref(),
            api_key,
            log,
        )
        .await
        {
            let file_refs: Vec<(&str, &[u8])> = remote_bundle
                .files
                .iter()
                .map(|(p, b)| (p.as_str(), b.as_slice()))
                .collect();
            match stage_and_swap_plugin_dir(home, &remote_bundle.version, &file_refs) {
                Ok(dir) => {
                    return Ok(StagedCurrentPlugin {
                        dir,
                        source_label: format!("cos-v{}", remote_bundle.version),
                        source_kind: "cos",
                        version: remote_bundle.version,
                    });
                }
                Err(err) => {
                    log.write_stage(
                        "WARN",
                        "orca.plugin",
                        format!("落盘远端 COS 钱包插件失败，回退本地可用版本: {err}"),
                        Some(api_key),
                    );
                }
            }
        }
    }

    // 复查落盘前 current/ 状态：若已完整且 >= 内嵌版本，绝不降级覆盖
    let latest_existing = inspect_intact_current_plugin_version(&current_dir);
    if let Some(ex_ver) = latest_existing {
        if !should_overwrite_current_dir(Some(&ex_ver), EMBEDDED_WALLET_PLUGIN_VERSION) {
            cleanup_legacy_embedded_plugin_dirs(home);
            return Ok(StagedCurrentPlugin {
                dir: current_dir,
                source_label: format!("existing-local-v{ex_ver}"),
                source_kind: "existing",
                version: ex_ver,
            });
        }
    }

    let dir = stage_and_swap_plugin_dir(
        home,
        EMBEDDED_WALLET_PLUGIN_VERSION,
        EMBEDDED_WALLET_PLUGIN_FILES,
    )?;
    Ok(StagedCurrentPlugin {
        dir,
        version: EMBEDDED_WALLET_PLUGIN_VERSION.to_owned(),
        source_label: format!("embedded-local-v{EMBEDDED_WALLET_PLUGIN_VERSION}"),
        source_kind: "embedded",
    })
}

/// 判断本机是否已有 30 分钟内写入、且与当前 API Key 指纹严格匹配的有效一次性只读交接凭据
/// （避免启动轮询期间重复换发 token，同时在切换账号或遗留无指纹旧文件时强制拒绝复用）。
pub fn has_fresh_handoff_file(home: &Path, expected_key_fingerprint: &str) -> bool {
    let expected_fp = expected_key_fingerprint.trim();
    if expected_fp.is_empty() {
        return false;
    }
    let path = handoff_file_path(home);
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    if age > HANDOFF_REUSE_MAX_AGE {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let token_ok = val
        .get("accessToken")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("tmo_") && t.len() >= 24);
    if !token_ok {
        return false;
    }
    val.get("keyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some(expected_fp)
}

/// 解析 `orca plugin list --json` 中的全部非 dev Token Matrix 钱包插件实例（同时兼容 `jasonmao-msj.wallet` 与 `local.wallet`）。
pub fn parse_installed_wallet_plugins(stdout: &str) -> Vec<InstalledWalletPlugin> {
    let Ok(root) = serde_json::from_str::<Value>(stdout) else {
        return Vec::new();
    };
    let Some(plugins) = root
        .pointer("/result/plugins")
        .and_then(Value::as_array)
        .or_else(|| root.get("plugins").and_then(Value::as_array))
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for plugin in plugins {
        if plugin.get("isDev").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let key = plugin
            .get("pluginKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let publisher = plugin
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let is_our_wallet = ALLOWED_WALLET_PLUGIN_KEYS.contains(&key)
            || (key.ends_with(".wallet") && publisher.eq_ignore_ascii_case("jasonmao-msj"));
        if !is_our_wallet {
            continue;
        }

        let version = plugin
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let status = plugin
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let needs_reconsent = plugin
            .get("needsReconsent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_kind = plugin
            .pointer("/source/kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_path = plugin
            .pointer("/source/path")
            .or_else(|| plugin.pointer("/source/reference"))
            .or_else(|| plugin.pointer("/source/dir"))
            .or_else(|| plugin.pointer("/source/folder"))
            .or_else(|| plugin.get("sourcePath"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        out.push(InstalledWalletPlugin {
            plugin_key: key.to_owned(),
            version,
            status,
            needs_reconsent,
            source_kind,
            source_path,
        });
    }
    out
}

/// 根据本机已安装的钱包插件实例列表规划平滑迁移、去重与升级动作：
/// - 只要存在 `jasonmao-msj.wallet`（即使其本身健康且版本达标），一律规划卸载迁移至国内 COS 托管的
///   `local.wallet`（调用方需先确保一次性只读交接凭据落盘，实现无感零登录切换）；
/// - `local.wallet` 已健康且指向稳定 `current/`（或源路径未报告）时返回 `AlreadySatisfied`；
/// - `local.wallet` 指向 `current/` 但版本偏低/异常时走原地 `UpdateLocalInPlace`；
/// - `local.wallet` 指向历史版本号目录（如 `v1.0.0`/`v1.1.0`）时走 `ReinstallLocalFromCurrent`（优先原地安装保密钥）。
pub fn plan_wallet_plugin_sync(
    entries: &[InstalledWalletPlugin],
    min_version: &str,
    current_dir: &Path,
) -> WalletPluginSyncPlan {
    let local_entry = entries.iter().find(|p| p.plugin_key == "local.wallet");
    let non_local_entries: Vec<&InstalledWalletPlugin> = entries
        .iter()
        .filter(|p| p.plugin_key != "local.wallet")
        .collect();

    if let Some(local) = local_entry {
        let uninstall_before: Vec<String> = non_local_entries
            .iter()
            .map(|p| p.plugin_key.clone())
            .collect();
        let has_current_dir_constraint = !current_dir.as_os_str().is_empty();
        let points_to_legacy_path = has_current_dir_constraint
            && local
                .source_path
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
            && !local.source_points_to_dir(current_dir);

        let action = if local.is_healthy(min_version) && !points_to_legacy_path {
            WalletPluginInstallAction::AlreadySatisfied {
                plugin_key: local.plugin_key.clone(),
                version: local.version.clone(),
            }
        } else if local.source_points_to_dir(current_dir) {
            WalletPluginInstallAction::UpdateLocalInPlace
        } else {
            WalletPluginInstallAction::ReinstallLocalFromCurrent
        };
        return WalletPluginSyncPlan {
            uninstall_before,
            action,
        };
    }

    // 过渡迁移策略：即便是健康且版本达标的 `jasonmao-msj.wallet`，也统一迁移为 COS 支持原地自更新的 `local.wallet`
    if !non_local_entries.is_empty() {
        return WalletPluginSyncPlan {
            uninstall_before: non_local_entries
                .iter()
                .map(|p| p.plugin_key.clone())
                .collect(),
            action: WalletPluginInstallAction::FreshInstallLocalFromCurrent,
        };
    }

    WalletPluginSyncPlan {
        uninstall_before: Vec::new(),
        action: WalletPluginInstallAction::FreshInstallLocalFromCurrent,
    }
}

/// 解析 `orca plugin list --json` 输出，判断 Token Matrix 钱包插件是否已唯一以 `local.wallet` 安装且版本达标。
pub fn parse_installed_wallet_plugin_status(
    stdout: &str,
    min_version: &str,
) -> WalletPluginListState {
    let entries = parse_installed_wallet_plugins(stdout);
    let plan = plan_wallet_plugin_sync(&entries, min_version, Path::new(""));
    if plan.uninstall_before.is_empty() {
        if let WalletPluginInstallAction::AlreadySatisfied {
            plugin_key,
            version,
        } = plan.action
        {
            return WalletPluginListState::AlreadySatisfied {
                plugin_key,
                version,
            };
        }
    }
    WalletPluginListState::NeedsInstallOrUpgrade
}

/// 原子写入一次性只读凭据交接文件（严格拦截 `sk-` 模型 Key，仅允许 `tmo_` + `wallet:read`，并绑定非敏感 `keyFingerprint`）。
/// 兼容 Windows 覆盖已有目标文件及杀软短暂文件锁重试。
pub fn write_plugin_handoff_file(
    home: &Path,
    token: &InstallerPluginToken,
    site_root: &str,
    key_fingerprint: &str,
) -> Result<PathBuf, String> {
    let access_token = token.access_token.trim();
    if !access_token.starts_with("tmo_") || access_token.len() < 24 {
        return Err("拒绝写入非法的只读钱包凭据格式".into());
    }
    if token.scope.trim() != "wallet:read" {
        return Err(format!("拒绝写入超出只读范围的插件凭据: {}", token.scope));
    }
    let clean_fp = key_fingerprint.trim();
    if clean_fp.is_empty() {
        return Err("拒绝写入缺少密钥指纹的钱包交接凭据".into());
    }

    let dir = home.join(".token-matrix");
    ensure_not_symlink_or_reparse(&dir)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建交接目录失败: {e}"))?;
    ensure_not_symlink_or_reparse(&dir)?;
    set_unix_mode(&dir, 0o700);

    let dest = handoff_file_path(home);
    ensure_not_symlink_or_reparse(&dest)?;
    let tmp = dir.join(format!(".orca-wallet-handoff.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    let payload = WalletHandoffFile {
        access_token: access_token.to_owned(),
        api_origin: site_root.trim().trim_end_matches('/').to_owned(),
        expires_at: token.expires_at.trim().to_owned(),
        key_fingerprint: clean_fp.to_owned(),
    };
    let bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("序列化钱包交接凭据失败: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        let _ = f.sync_all();
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("写入临时交接文件失败: {e}"))?;
        let _ = f.sync_all();
    }

    if let Err(first_err) = std::fs::rename(&tmp, &dest) {
        if dest.exists() {
            let mut replaced = false;
            let mut last_err = first_err;
            for attempt in 0..3 {
                let _ = std::fs::remove_file(&dest);
                match std::fs::rename(&tmp, &dest) {
                    Ok(()) => {
                        replaced = true;
                        break;
                    }
                    Err(e) => {
                        last_err = e;
                        if attempt < 2 {
                            std::thread::sleep(Duration::from_millis(80));
                        }
                    }
                }
            }
            if !replaced {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("落盘钱包交接文件失败: {last_err}"));
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("落盘钱包交接文件失败: {first_err}"));
        }
    }
    Ok(dest)
}

/// 判断给定候选可执行文件是否为 Orca Electron GUI 主程序（而非 `orca` CLI），防止在 Windows 上
/// 因 NTFS 大小写不敏感误拉起 GUI `Orca.exe` 导致安装末尾卡死 20-50 秒。
pub fn is_gui_orca_binary(candidate: &Path, installed_orca_exe: Option<&Path>) -> bool {
    if let Some(gui) = installed_orca_exe {
        let ca = std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
        let cb = std::fs::canonicalize(gui).unwrap_or_else(|_| gui.to_path_buf());
        let same = if cfg!(windows) {
            ca.to_string_lossy()
                .eq_ignore_ascii_case(&cb.to_string_lossy())
        } else {
            ca == cb
        };
        if same {
            return true;
        }
    }
    if let Some(parent) = candidate.parent() {
        if parent.join("resources").join("app.asar").is_file()
            || parent.join("resources").join("app").is_dir()
        {
            return true;
        }
    }
    false
}

/// 纯函数：列出 Linux 平台可能存在 StablyAI `orca-ide` CLI 的候选路径（优先 `orca-ide`，避免误命中 GNOME 读屏器 `/usr/bin/orca`）。
pub fn linux_orca_cli_candidates(
    home: &Path,
    installed_orca_exe: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let apps_unpacked_cli = home
        .join(".local/share/token-matrix/apps/orca-unpacked/squashfs-root/resources/bin/orca-ide");

    if let Some(exe) = installed_orca_exe {
        if let Some(install_dir) = exe.parent() {
            out.push(install_dir.join("resources").join("bin").join("orca-ide"));
            out.push(install_dir.join("resources").join("bin").join("orca"));
        }
    }
    out.push(apps_unpacked_cli);
    out.push(home.join(".local/bin/orca-ide"));
    out.push(PathBuf::from("/usr/local/bin/orca-ide"));
    out.push(PathBuf::from("/usr/bin/orca-ide"));
    out.push(PathBuf::from("/opt/Orca/resources/bin/orca-ide"));
    out.push(PathBuf::from("/opt/orca-ide/resources/bin/orca-ide"));
    out.push(PathBuf::from("/opt/orca/resources/bin/orca-ide"));
    out.push(home.join(".local/bin/orca"));
    out.push(PathBuf::from("/usr/local/bin/orca"));
    out
}

/// 列出当前平台可能存在 `orca` CLI 的标准路径，优先从已安装的 `Orca.exe` / `Orca.app` / Linux AppImage 相对位置解析。
pub fn orca_cli_candidates(
    home: &Path,
    local_app_data: Option<&Path>,
    installed_orca_exe: Option<&Path>,
) -> Vec<PathBuf> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = local_app_data;
        return linux_orca_cli_candidates(home, installed_orca_exe);
    }

    #[cfg(any(target_os = "macos", windows))]
    let mut out = Vec::new();

    #[cfg(any(target_os = "macos", windows))]
    if let Some(exe) = installed_orca_exe {
        #[cfg(target_os = "macos")]
        {
            if let Some(app_bundle) = exe
                .ancestors()
                .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
            {
                out.push(app_bundle.join("Contents/Resources/bin/orca"));
            }
        }
        #[cfg(windows)]
        {
            if let Some(install_dir) = exe.parent() {
                out.push(install_dir.join("resources").join("bin").join("orca.exe"));
                out.push(install_dir.join("resources").join("bin").join("orca.cmd"));
                out.push(install_dir.join("bin").join("orca.exe"));
                out.push(install_dir.join("bin").join("orca.cmd"));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = local_app_data;
        out.push(PathBuf::from(
            "/Applications/Orca.app/Contents/Resources/bin/orca",
        ));
        out.push(home.join("Applications/Orca.app/Contents/Resources/bin/orca"));
        out.push(PathBuf::from("/opt/homebrew/bin/orca"));
        out.push(PathBuf::from("/usr/local/bin/orca"));
        out.push(home.join(".local/bin/orca"));
    }
    #[cfg(windows)]
    {
        if let Some(lad) = local_app_data {
            out.push(
                lad.join("Programs")
                    .join("Orca")
                    .join("resources")
                    .join("bin")
                    .join("orca.exe"),
            );
            out.push(
                lad.join("Programs")
                    .join("Orca")
                    .join("resources")
                    .join("bin")
                    .join("orca.cmd"),
            );
            out.push(lad.join("Programs").join("Orca").join("bin").join("orca.exe"));
            out.push(lad.join("Orca").join("resources").join("bin").join("orca.exe"));
        }
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(pf) = std::env::var(env_key) {
                let pfb = PathBuf::from(pf);
                out.push(pfb.join("Orca").join("resources").join("bin").join("orca.exe"));
                out.push(pfb.join("Orca").join("resources").join("bin").join("orca.cmd"));
            }
        }
        out.push(home.join(".local").join("bin").join("orca.exe"));
        out.push(home.join(".local").join("bin").join("orca.cmd"));
    }
    #[cfg(any(target_os = "macos", windows))]
    out
}

fn resolve_orca_cli_binary(home: &Path, installed_orca_exe: Option<&Path>) -> Option<PathBuf> {
    let lad = dirs::data_local_dir();
    for cand in orca_cli_candidates(home, lad.as_deref(), installed_orca_exe) {
        if cand.is_file()
            && !is_gui_orca_binary(&cand, installed_orca_exe)
            && !super::desktop::is_gnome_screen_reader_orca(&cand)
        {
            return Some(cand);
        }
    }
    which_orca_cli_in_path(installed_orca_exe)
}

fn which_orca_cli_in_path(installed_orca_exe: Option<&Path>) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["orca.cmd", "orca.exe"]
    } else if cfg!(target_os = "linux") {
        &["orca-ide", "orca"]
    } else {
        &["orca"]
    };
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file()
                && !is_gui_orca_binary(&cand, installed_orca_exe)
                && !super::desktop::is_gnome_screen_reader_orca(&cand)
            {
                return Some(cand);
            }
        }
    }
    None
}

fn is_valid_approval_fingerprint(fp: &str) -> bool {
    let Some(hex) = fp.strip_prefix("ap1-") else {
        return false;
    };
    hex.len() == 32
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 严格 **fail-closed** 解析 `orca plugin install/update ... --json` 退出码 3 返回的审批载荷：
/// - 必须显式包含 `grants` 对象、`execution == "trusted-worker"` 及非空 `capabilities` 数组；
/// - 每一项 capability 都必须落在 `ALLOWED_PLUGIN_CAPABILITIES` 白名单内；
/// - 拒绝任何非空的 `grants.replacements` 声明；
/// - 强制要求 `pluginKey == Some("local.wallet")`（本地签名包安装）；
/// - 强制校验 `fingerprint` 严格匹配 `^ap1-[0-9a-f]{32}$`；
/// 任何缺失或越权字段一律拒批，绝不盲目 `--approve`。
pub fn parse_and_verify_approval_challenge(stdout: &str) -> Result<VerifiedApprovalChallenge, String> {
    let root: Value =
        serde_json::from_str(stdout).map_err(|e| format!("解析 Orca 插件审批 JSON 失败: {e}"))?;
    let err_obj = root
        .get("error")
        .ok_or_else(|| "审批响应缺少 error 字段".to_owned())?;
    let code = err_obj.get("code").and_then(Value::as_str).unwrap_or("");
    if code != "approval_required" && code != "approval_stale" {
        return Err(format!("非预期 Orca 插件错误码: {code}"));
    }

    let data = err_obj
        .get("data")
        .ok_or_else(|| "审批响应缺少 error.data 字段".to_owned())?;

    let grants = data
        .get("grants")
        .or_else(|| data.pointer("/plugin/grants"))
        .ok_or_else(|| "审批响应缺少 grants 权限声明，拒绝自动审批".to_owned())?;

    let exec = grants
        .get("execution")
        .and_then(Value::as_str)
        .ok_or_else(|| "审批响应缺少 execution 执行级别声明".to_owned())?;
    if exec != "trusted-worker" {
        return Err(format!("插件执行级别不匹配: {exec}"));
    }

    if let Some(replacements) = grants.get("replacements") {
        if is_non_empty_json_value(replacements) {
            return Err("拦截到非空的 grants.replacements 替换声明，拒绝自动审批".to_owned());
        }
    }

    let caps = grants
        .get("capabilities")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "审批响应缺少有效的 capabilities 白名单声明".to_owned())?;

    for cap in caps {
        let kind = cap
            .get("kind")
            .and_then(Value::as_str)
            .or_else(|| cap.as_str())
            .unwrap_or("");
        if kind.is_empty() || !ALLOWED_PLUGIN_CAPABILITIES.contains(&kind) {
            return Err(format!("拦截到白名单之外的插件能力申请: {kind}"));
        }
    }

    let plugin_key = data
        .get("pluginKey")
        .or_else(|| data.pointer("/plugin/pluginKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if plugin_key.as_deref() != Some("local.wallet") {
        return Err(format!(
            "本地安装审批要求 pluginKey 为 local.wallet（实际={plugin_key:?}）"
        ));
    }

    let fingerprint = data
        .get("approvalFingerprint")
        .or_else(|| data.get("consentFingerprint"))
        .or_else(|| data.get("fingerprint"))
        .or_else(|| data.get("approve"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| extract_approve_flag(data))
        .ok_or_else(|| "审批响应未提供审批指纹".to_owned())?;

    if !is_valid_approval_fingerprint(&fingerprint) {
        return Err(format!(
            "审批指纹格式不符合 ^ap1-[0-9a-f]{{32}}$ 安全规范: {fingerprint}"
        ));
    }

    Ok(VerifiedApprovalChallenge {
        fingerprint,
        plugin_key,
    })
}

fn extract_approve_flag(data: &Value) -> Option<String> {
    let candidates = [
        data.get("approveCommand").and_then(Value::as_str),
        data.get("command").and_then(Value::as_str),
    ];
    for cmd in candidates.into_iter().flatten() {
        let mut iter = cmd.split_whitespace();
        while let Some(tok) = iter.next() {
            if tok == "--approve" {
                if let Some(fp) = iter.next() {
                    let clean = fp.trim_matches(|c| c == '"' || c == '\'');
                    if !clean.is_empty() {
                        return Some(clean.to_owned());
                    }
                }
            }
        }
    }
    if let Some(steps) = data.get("nextSteps").and_then(Value::as_array) {
        for step in steps {
            if let Some(line) = step.as_str() {
                let mut iter = line.split_whitespace();
                while let Some(tok) = iter.next() {
                    if tok == "--approve" {
                        if let Some(fp) = iter.next() {
                            let clean = fp.trim_matches(|c| c == '"' || c == '\'' || c == '`');
                            if !clean.is_empty() {
                                return Some(clean.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn preferred_cli_detail(stdout: &str, stderr: &str, api_key: &str) -> String {
    let raw = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    Diagnostics::excerpt(raw, Some(api_key), 200)
}

/// 识别 `orca plugin system on` 因 Orca 桌面主进程尚未启动（缺失 `orca-runtime.json`）而返回的常规未就绪输出，
/// 避免把大段 `"ok": false` 原始 JSON 倾倒进装机报告造成误报。
pub fn is_orca_host_not_running_output(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    combined.contains("orca-runtime.json")
        || combined.contains("could not read orca runtime metadata")
        || combined.contains("orca runtime metadata")
        || combined.contains("runtime_not_running")
        || combined.contains("host_not_running")
        || combined.contains("orca is not running")
}

async fn run_orca_plugin_cmd(
    orca_bin: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let mut cmd = if cfg!(windows)
        && orca_bin
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        let mut c = Command::new(comspec);
        c.args(["/d", "/s", "/c"]);
        c.arg(orca_bin);
        c.args(args);
        c
    } else {
        let mut c = Command::new(orca_bin);
        c.args(args);
        c
    };

    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let label = args
        .iter()
        .take(3)
        .map(|s| s.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("执行 orca {label} 超时"))?
        .map_err(|e| format!("启动 orca CLI 失败: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((code, stdout, stderr))
}

async fn ensure_handoff_file_best_effort(
    home: &Path,
    site_root: &str,
    api_key: &str,
    log: &Diagnostics,
) -> bool {
    let key_fp = crate::credential::key_fingerprint(api_key);
    if has_fresh_handoff_file(home, &key_fp) {
        return true;
    }
    if let Some(token) = site_config::exchange_installer_plugin_token(site_root, api_key, log).await
    {
        match write_plugin_handoff_file(home, &token, site_root, &key_fp) {
            Ok(_) => {
                log.write_stage(
                    "INFO",
                    "orca.plugin",
                    "已落盘 Orca 钱包插件一次性只读交接凭据（首次启动后自动转存系统钥匙串并销毁）",
                    Some(api_key),
                );
                return true;
            }
            Err(err) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("写入 Orca 钱包交接凭据失败（不影响装机）: {err}"),
                    Some(api_key),
                );
            }
        }
    }
    false
}

async fn uninstall_wallet_plugin_best_effort(
    orca_bin: &Path,
    plugin_key: &str,
    api_key: &str,
    log: &Diagnostics,
) {
    let args = vec![
        OsString::from("plugin"),
        OsString::from("uninstall"),
        OsString::from(plugin_key),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(orca_bin, &args, ORCA_CLI_FAST_TIMEOUT).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("已卸载旧版或重复 Orca 钱包插件实例 ({plugin_key})"),
                Some(api_key),
            );
        }
        Ok((code, stdout, stderr)) => {
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("卸载旧版 Orca 钱包插件 {plugin_key} 返回退出码 {code}（detail={detail}）"),
                Some(api_key),
            );
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("卸载旧版 Orca 钱包插件 {plugin_key} 跳过: {err}"),
                Some(api_key),
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalUpdateOutcome {
    Updated,
    SecurityRejected,
    FailedFallbackReinstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallAttemptOutcome {
    Installed,
    SecurityRejected,
    Failed,
}

impl InstallAttemptOutcome {
    fn into_setup_result(
        self,
        version: Option<String>,
        source: Option<String>,
        handoff_written: bool,
        elapsed_ms: u64,
    ) -> OrcaWalletPluginSetupResult {
        match self {
            Self::Installed => OrcaWalletPluginSetupResult {
                outcome: OrcaWalletPluginOutcome::Installed,
                report: WalletPluginReport {
                    status: "installed".into(),
                    version,
                    source,
                    handoff_written,
                    deferred: false,
                    reason_code: None,
                    elapsed_ms: Some(elapsed_ms),
                },
            },
            Self::SecurityRejected => OrcaWalletPluginSetupResult {
                outcome: OrcaWalletPluginOutcome::Skipped,
                report: WalletPluginReport {
                    status: "failed".into(),
                    version,
                    source,
                    handoff_written,
                    deferred: false,
                    reason_code: Some("approval_rejected".into()),
                    elapsed_ms: Some(elapsed_ms),
                },
            },
            Self::Failed => OrcaWalletPluginSetupResult {
                outcome: OrcaWalletPluginOutcome::Skipped,
                report: WalletPluginReport {
                    status: "failed".into(),
                    version,
                    source,
                    handoff_written,
                    deferred: false,
                    reason_code: Some("install_failed".into()),
                    elapsed_ms: Some(elapsed_ms),
                },
            },
        }
    }
}

async fn run_local_wallet_update_with_approval(
    orca_bin: &Path,
    source_label: &str,
    api_key: &str,
    log: &Diagnostics,
) -> LocalUpdateOutcome {
    let update_args = vec![
        OsString::from("plugin"),
        OsString::from("update"),
        OsString::from("local.wallet"),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(orca_bin, &update_args, ORCA_CLI_INSTALL_TIMEOUT).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 钱包插件已原地升级就绪 ({source_label})"),
                Some(api_key),
            );
            LocalUpdateOutcome::Updated
        }
        Ok((3, stdout, _)) => match parse_and_verify_approval_challenge(&stdout) {
            Ok(challenge) => {
                let approve_args = vec![
                    OsString::from("plugin"),
                    OsString::from("update"),
                    OsString::from("local.wallet"),
                    OsString::from("--approve"),
                    OsString::from(&challenge.fingerprint),
                    OsString::from("--json"),
                ];
                match run_orca_plugin_cmd(orca_bin, &approve_args, ORCA_CLI_INSTALL_TIMEOUT).await {
                    Ok((0, _, _)) => {
                        log.write_stage(
                            "INFO",
                            "orca.plugin",
                            format!(
                                "已通过权限白名单校验并原地升级 Orca 钱包插件 ({source_label})"
                            ),
                            Some(api_key),
                        );
                        LocalUpdateOutcome::Updated
                    }
                    Ok((code, stdout, stderr)) => {
                        let detail = preferred_cli_detail(&stdout, &stderr, api_key);
                        log.write_stage(
                            "INFO",
                            "orca.plugin",
                            format!("审批升级 local.wallet 失败（exit={code}, detail={detail}），将回退重装"),
                            Some(api_key),
                        );
                        LocalUpdateOutcome::FailedFallbackReinstall
                    }
                    Err(err) => {
                        log.write_stage(
                            "INFO",
                            "orca.plugin",
                            format!("审批升级 local.wallet 异常（{err}），将回退重装"),
                            Some(api_key),
                        );
                        LocalUpdateOutcome::FailedFallbackReinstall
                    }
                }
            }
            Err(reason) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("已拒绝自动审批 Orca 钱包插件升级: {reason}"),
                    Some(api_key),
                );
                LocalUpdateOutcome::SecurityRejected
            }
        },
        Ok((code, stdout, stderr)) => {
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("原地升级 local.wallet 未完成（exit={code}, detail={detail}），将回退重装"),
                Some(api_key),
            );
            LocalUpdateOutcome::FailedFallbackReinstall
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 local.wallet 原地升级异常（{err}），将回退重装"),
                Some(api_key),
            );
            LocalUpdateOutcome::FailedFallbackReinstall
        }
    }
}

async fn run_install_with_approval(
    orca_bin: &Path,
    source_arg: &OsString,
    source_label: &str,
    allow_auto_approve: bool,
    api_key: &str,
    log: &Diagnostics,
) -> InstallAttemptOutcome {
    let install_args = vec![
        OsString::from("plugin"),
        OsString::from("install"),
        source_arg.clone(),
        OsString::from("--json"),
    ];
    match run_orca_plugin_cmd(orca_bin, &install_args, ORCA_CLI_INSTALL_TIMEOUT).await {
        Ok((0, _, _)) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("Orca 钱包插件已静默安装就绪 ({source_label})"),
                Some(api_key),
            );
            InstallAttemptOutcome::Installed
        }
        Ok((3, stdout, _)) => {
            if !allow_auto_approve {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    "检测到自定义插件源覆盖，出于安全策略已禁止自动审批",
                    Some(api_key),
                );
                return InstallAttemptOutcome::SecurityRejected;
            }
            match parse_and_verify_approval_challenge(&stdout) {
                Ok(challenge) => {
                    let approve_args = vec![
                        OsString::from("plugin"),
                        OsString::from("install"),
                        source_arg.clone(),
                        OsString::from("--approve"),
                        OsString::from(&challenge.fingerprint),
                        OsString::from("--json"),
                    ];
                    match run_orca_plugin_cmd(orca_bin, &approve_args, ORCA_CLI_INSTALL_TIMEOUT)
                        .await
                    {
                        Ok((0, _, _)) => {
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!(
                                    "已通过权限白名单校验并安装 Orca 钱包插件 ({source_label})"
                                ),
                                Some(api_key),
                            );
                            InstallAttemptOutcome::Installed
                        }
                        Ok((code, stdout, stderr)) => {
                            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("审批安装 Orca 钱包插件返回退出码 {code}（detail={detail}，不影响 Orca 使用）"),
                                Some(api_key),
                            );
                            InstallAttemptOutcome::Failed
                        }
                        Err(err) => {
                            log.write_stage(
                                "INFO",
                                "orca.plugin",
                                format!("审批安装 Orca 钱包插件跳过: {err}"),
                                Some(api_key),
                            );
                            InstallAttemptOutcome::Failed
                        }
                    }
                }
                Err(reason) => {
                    log.write_stage(
                        "WARN",
                        "orca.plugin",
                        format!("已拒绝自动审批 Orca 钱包插件: {reason}"),
                        Some(api_key),
                    );
                    InstallAttemptOutcome::SecurityRejected
                }
            }
        }
        Ok((code, stdout, stderr)) => {
            let detail = preferred_cli_detail(&stdout, &stderr, api_key);
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("安装 Orca 钱包插件未完成（exit={code}, detail={detail}，不影响装机）"),
                Some(api_key),
            );
            InstallAttemptOutcome::Failed
        }
        Err(err) => {
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 Orca 插件安装跳过: {err}"),
                Some(api_key),
            );
            InstallAttemptOutcome::Failed
        }
    }
}

/// 在安装/升级或打开 Orca 后静默完成 COS 优先插件落盘、迁移升级与首次零登录只读凭据交接（全程 best-effort，不阻断主流程）：
/// 1. 在返回 `HostNotReady` 之前优先将验签后的 COS（或内嵌兜底）插件原子预落盘至 `~/.token-matrix/orca-wallet-plugin/current/`，
///    保证后续后台 watcher 重试无需重复请求 `/api/downloads/orca-wallet/latest`；
/// 2. 若 Orca 尚未打开，则落盘绑定 `keyFingerprint` 的一次性 `wallet:read` 只读凭据并返回 `HostNotReady`，由调用方监听 Orca 启动后补装；
/// 3. 对 `jasonmao-msj.wallet`（即使健康）平滑迁移至 COS 支持原地自更新的 `local.wallet`（迁移前先确保交接凭据落盘）；
/// 4. 对历史路径迁移优先原地 `install current/` 以保留 Orca 加密凭据（`secrets.json.enc`），仅失败时回退卸载重装；
/// 5. 全部审批严格 fail-closed 核验 `ap1-[0-9a-f]{32}`、`local.wallet` 与最小 `grants` 白名单。
pub async fn setup_orca_wallet_plugin_best_effort(
    home: &Path,
    installed_orca_exe: Option<&Path>,
    site_root: &str,
    api_key: &str,
    options: OrcaWalletPluginSetupOptions<'_>,
    log: &Diagnostics,
) -> OrcaWalletPluginOutcome {
    setup_orca_wallet_plugin_detailed(home, installed_orca_exe, site_root, api_key, options, log)
        .await
        .outcome
}

pub async fn setup_orca_wallet_plugin_detailed(
    home: &Path,
    installed_orca_exe: Option<&Path>,
    site_root: &str,
    api_key: &str,
    options: OrcaWalletPluginSetupOptions<'_>,
    log: &Diagnostics,
) -> OrcaWalletPluginSetupResult {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let env_override = std::env::var("TOKEN_MATRIX_ORCA_PLUGIN_SOURCE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    // 先预落盘验证后的 COS/内嵌插件目录至 current/（在检查 HostNotReady 之前完成一次，避免 watcher 轮询重复请求远端）
    let staged = if env_override.is_none() {
        match prepare_wallet_plugin_current_dir(home, site_root, options, api_key, log).await {
            Ok(s) => Some(s),
            Err(err) => {
                log.write_stage(
                    "WARN",
                    "orca.plugin",
                    format!("预落盘 Orca 钱包插件目录失败: {err}"),
                    Some(api_key),
                );
                None
            }
        }
    } else {
        None
    };

    let staged_ver = staged.as_ref().map(|s| s.version.clone());
    let staged_src = staged.as_ref().map(|s| s.source_kind.to_owned());

    let Some(orca_bin) = resolve_orca_cli_binary(home, installed_orca_exe) else {
        let handoff_ok = ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
        log.write_stage(
            "INFO",
            "orca.plugin",
            "未检测到独立的 orca CLI 入口，跳过自动安装钱包插件",
            Some(api_key),
        );
        return OrcaWalletPluginSetupResult {
            outcome: OrcaWalletPluginOutcome::Skipped,
            report: WalletPluginReport {
                status: "skipped".into(),
                version: staged_ver,
                source: staged_src,
                handoff_written: handoff_ok,
                deferred: false,
                reason_code: Some("cli_missing".into()),
                elapsed_ms: Some(elapsed()),
            },
        };
    };

    let sys_args: Vec<OsString> = ["plugin", "system", "on", "--json"]
        .into_iter()
        .map(OsString::from)
        .collect();
    match run_orca_plugin_cmd(&orca_bin, &sys_args, ORCA_CLI_FAST_TIMEOUT).await {
        Ok((0, _, _)) => {}
        Ok((code, stdout, stderr)) => {
            let handoff_ok = ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
            if is_orca_host_not_running_output(&stdout, &stderr) {
                let ver_label = staged_ver
                    .as_deref()
                    .map(|v| format!(" v{v}"))
                    .unwrap_or_default();
                log.write_stage(
                    "INFO",
                    "orca.plugin",
                    format!("Orca 尚未启动，已预置钱包插件{ver_label}与只读交接凭据，待打开 Orca 后自动启用"),
                    Some(api_key),
                );
            } else {
                let detail = preferred_cli_detail(&stdout, &stderr, api_key);
                log.write_stage(
                    "INFO",
                    "orca.plugin",
                    format!("Orca 插件宿主暂未就绪（system on exit={code}, detail={detail}），待打开 Orca 后自动补装钱包插件"),
                    Some(api_key),
                );
            }
            return OrcaWalletPluginSetupResult {
                outcome: OrcaWalletPluginOutcome::HostNotReady,
                report: WalletPluginReport {
                    status: "pending_host".into(),
                    version: staged_ver,
                    source: staged_src,
                    handoff_written: handoff_ok,
                    deferred: false,
                    reason_code: Some("host_not_ready".into()),
                    elapsed_ms: Some(elapsed()),
                },
            };
        }
        Err(err) => {
            let handoff_ok = ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
            log.write_stage(
                "INFO",
                "orca.plugin",
                format!("调用 Orca 插件宿主暂未就绪: {err}"),
                Some(api_key),
            );
            return OrcaWalletPluginSetupResult {
                outcome: OrcaWalletPluginOutcome::HostNotReady,
                report: WalletPluginReport {
                    status: "pending_host".into(),
                    version: staged_ver,
                    source: staged_src,
                    handoff_written: handoff_ok,
                    deferred: false,
                    reason_code: Some("host_not_ready".into()),
                    elapsed_ms: Some(elapsed()),
                },
            };
        }
    }

    if let Some(custom) = env_override {
        let handoff_ok = ensure_handoff_file_best_effort(home, site_root, api_key, log).await;
        let source_arg = OsString::from(&custom);
        return run_install_with_approval(&orca_bin, &source_arg, &custom, false, api_key, log)
            .await
            .into_setup_result(None, Some("custom".into()), handoff_ok, elapsed());
    }

    let Some(staged) = staged else {
        return OrcaWalletPluginSetupResult {
            outcome: OrcaWalletPluginOutcome::Skipped,
            report: WalletPluginReport {
                status: "failed".into(),
                version: None,
                source: None,
                handoff_written: false,
                deferred: false,
                reason_code: Some("stage_failed".into()),
                elapsed_ms: Some(elapsed()),
            },
        };
    };

    let list_args: Vec<OsString> = ["plugin", "list", "--json"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let entries = match run_orca_plugin_cmd(&orca_bin, &list_args, ORCA_CLI_FAST_TIMEOUT).await {
        Ok((0, stdout, _)) => parse_installed_wallet_plugins(&stdout),
        _ => Vec::new(),
    };
    let plan = plan_wallet_plugin_sync(&entries, &staged.version, &staged.dir);

    // 卸载旧版或迁移 `jasonmao-msj.wallet` 之前先确保一次性只读交接凭据已就绪，实现无感无缝切换
    let will_mutate = !plan.uninstall_before.is_empty()
        || !matches!(plan.action, WalletPluginInstallAction::AlreadySatisfied { .. });
    let mut handoff_ok = if will_mutate {
        ensure_handoff_file_best_effort(home, site_root, api_key, log).await
    } else {
        has_fresh_handoff_file(home, &crate::credential::key_fingerprint(api_key))
    };

    for legacy_key in &plan.uninstall_before {
        uninstall_wallet_plugin_best_effort(&orca_bin, legacy_key, api_key, log).await;
    }

    if let WalletPluginInstallAction::AlreadySatisfied {
        plugin_key,
        version,
    } = plan.action
    {
        log.write_stage(
            "INFO",
            "orca.plugin",
            format!("已检测到 Orca 钱包插件就绪（{plugin_key} v{version}），无需重复安装"),
            Some(api_key),
        );
        return OrcaWalletPluginSetupResult {
            outcome: OrcaWalletPluginOutcome::AlreadyReady,
            report: WalletPluginReport {
                status: "already_ready".into(),
                version: Some(version),
                source: Some(staged.source_kind.to_owned()),
                handoff_written: handoff_ok,
                deferred: false,
                reason_code: None,
                elapsed_ms: Some(elapsed()),
            },
        };
    }

    let source_arg = staged.dir.as_os_str().to_os_string();
    let source_label = staged.source_label.as_str();
    let ver_opt = Some(staged.version.clone());
    let src_opt = Some(staged.source_kind.to_owned());

    match plan.action {
        WalletPluginInstallAction::UpdateLocalInPlace => {
            match run_local_wallet_update_with_approval(&orca_bin, source_label, api_key, log).await
            {
                LocalUpdateOutcome::Updated => OrcaWalletPluginSetupResult {
                    outcome: OrcaWalletPluginOutcome::Installed,
                    report: WalletPluginReport {
                        status: "installed".into(),
                        version: ver_opt,
                        source: src_opt,
                        handoff_written: handoff_ok,
                        deferred: false,
                        reason_code: None,
                        elapsed_ms: Some(elapsed()),
                    },
                },
                LocalUpdateOutcome::SecurityRejected => OrcaWalletPluginSetupResult {
                    outcome: OrcaWalletPluginOutcome::Skipped,
                    report: WalletPluginReport {
                        status: "failed".into(),
                        version: ver_opt,
                        source: src_opt,
                        handoff_written: handoff_ok,
                        deferred: false,
                        reason_code: Some("approval_rejected".into()),
                        elapsed_ms: Some(elapsed()),
                    },
                },
                LocalUpdateOutcome::FailedFallbackReinstall => {
                    handoff_ok =
                        ensure_handoff_file_best_effort(home, site_root, api_key, log).await
                            || handoff_ok;
                    uninstall_wallet_plugin_best_effort(&orca_bin, "local.wallet", api_key, log)
                        .await;
                    run_install_with_approval(&orca_bin, &source_arg, source_label, true, api_key, log)
                        .await
                        .into_setup_result(ver_opt, src_opt, handoff_ok, elapsed())
                }
            }
        }
        WalletPluginInstallAction::ReinstallLocalFromCurrent => {
            // 优先原地 install current/ 以保留 Orca plugins-data/local.wallet/secrets.json.enc；仅失败时回退卸载重装
            match run_install_with_approval(&orca_bin, &source_arg, source_label, true, api_key, log)
                .await
            {
                InstallAttemptOutcome::Installed => InstallAttemptOutcome::Installed
                    .into_setup_result(ver_opt, src_opt, handoff_ok, elapsed()),
                InstallAttemptOutcome::SecurityRejected => InstallAttemptOutcome::SecurityRejected
                    .into_setup_result(ver_opt, src_opt, handoff_ok, elapsed()),
                InstallAttemptOutcome::Failed => {
                    log.write_stage(
                        "INFO",
                        "orca.plugin",
                        "原地迁移 local.wallet 至 current/ 未直接生效，回退先卸载后重装",
                        Some(api_key),
                    );
                    handoff_ok =
                        ensure_handoff_file_best_effort(home, site_root, api_key, log).await
                            || handoff_ok;
                    uninstall_wallet_plugin_best_effort(&orca_bin, "local.wallet", api_key, log)
                        .await;
                    run_install_with_approval(
                        &orca_bin,
                        &source_arg,
                        source_label,
                        true,
                        api_key,
                        log,
                    )
                    .await
                    .into_setup_result(ver_opt, src_opt, handoff_ok, elapsed())
                }
            }
        }
        WalletPluginInstallAction::FreshInstallLocalFromCurrent => {
            run_install_with_approval(&orca_bin, &source_arg, source_label, true, api_key, log)
                .await
                .into_setup_result(ver_opt, src_opt, handoff_ok, elapsed())
        }
        WalletPluginInstallAction::AlreadySatisfied { version, .. } => OrcaWalletPluginSetupResult {
            outcome: OrcaWalletPluginOutcome::AlreadyReady,
            report: WalletPluginReport {
                status: "already_ready".into(),
                version: Some(version),
                source: src_opt,
                handoff_written: handoff_ok,
                deferred: false,
                reason_code: None,
                elapsed_ms: Some(elapsed()),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use flate2::write::GzEncoder;
    use flate2::Compression;

    const TEST_VALID_FP: &str = "ap1-0123456789abcdef0123456789abcdef";

    fn test_signing_key() -> (SigningKey, String) {
        let sk = SigningKey::from_bytes(&[0x42u8; 32]);
        let pk_bytes = sk.verifying_key().to_bytes();
        let mut hex = String::with_capacity(64);
        for b in pk_bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        (sk, hex)
    }

    fn sign_bundle(sk: &SigningKey, version: &str, compressed: &[u8]) -> (String, String) {
        let sha = sha256_hex(compressed);
        let payload = canonical_wallet_bundle_signing_payload(version, &sha, compressed.len());
        let sig = sk.sign(payload.as_bytes());
        let sig_b64 = BASE64_STANDARD.encode(sig.to_bytes());
        (sha, sig_b64)
    }

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    fn make_bundle_file_entry(path: &str, bytes: &[u8]) -> Value {
        serde_json::json!({
            "path": path,
            "size": bytes.len(),
            "sha256": sha256_hex(bytes),
            "base64": BASE64_STANDARD.encode(bytes),
        })
    }

    fn make_valid_manifest_json(version: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "manifestVersion": 2,
            "execution": "trusted-worker",
            "id": "wallet",
            "name": "Token Matrix 钱包",
            "version": version,
            "icon": "assets/icon.png",
            "engines": { "orca": ">=1.4.300" },
            "main": "src/worker.ts",
            "capabilities": [
                { "kind": "storage:own" },
                { "kind": "settings:own" },
                { "kind": "secrets:own" },
                { "kind": "notifications:show" }
            ],
            "contributes": {
                "panels": [
                    { "id": "wallet", "title": "Wallet", "entry": "src/panel.html", "ui": "html" }
                ],
                "commands": [
                    { "id": "wallet.refresh", "title": "Refresh" }
                ]
            }
        }))
        .unwrap()
    }

    fn make_valid_png() -> Vec<u8> {
        let mut v = PNG_MAGIC.to_vec();
        v.extend_from_slice(b"mock-png-body");
        v
    }

    fn make_valid_bundle_doc(version: &str) -> Value {
        let manifest = make_valid_manifest_json(version);
        let worker = format!("const PLUGIN_VERSION = \"{version}\";\nexport default {{}};\n");
        let panel = b"<html><body>wallet</body></html>".to_vec();
        let icon = make_valid_png();
        serde_json::json!({
            "schemaVersion": 1,
            "pluginId": "wallet",
            "version": version,
            "minOrca": "1.4.300",
            "publishedAt": "2026-12-20T17:30:00.000Z",
            "files": [
                make_bundle_file_entry("orca-plugin.json", &manifest),
                make_bundle_file_entry("src/worker.ts", worker.as_bytes()),
                make_bundle_file_entry("src/panel.html", &panel),
                make_bundle_file_entry("assets/icon.png", &icon),
            ]
        })
    }

    #[test]
    fn ed25519_pinned_k1_key_parses_and_verifies_valid_and_tampered_signatures() {
        // Verify pinned production k1 public key parses cleanly into VerifyingKey
        let (_, k1_hex) = TRUSTED_WALLET_RELEASE_KEYS
            .iter()
            .find(|(id, _)| *id == "k1")
            .expect("pinned k1 key must exist");
        let k1_bytes = decode_hex_32(k1_hex).expect("k1 hex must be valid 32 bytes");
        assert!(VerifyingKey::from_bytes(&k1_bytes).is_ok());

        // Deterministic test keypair sign & verify_strict
        let (sk, pk_hex) = test_signing_key();
        let keys = [("k1", pk_hex.as_str())];
        let payload_bytes = b"sample-compressed-bundle";
        let (sha, sig_b64) = sign_bundle(&sk, "1.2.0", payload_bytes);

        assert!(verify_wallet_bundle_signature_with_keys(
            &keys,
            "k1",
            &sig_b64,
            "1.2.0",
            &sha,
            payload_bytes.len()
        )
        .is_ok());

        // Unknown keyId rejected
        assert!(verify_wallet_bundle_signature_with_keys(
            &keys,
            "k9",
            &sig_b64,
            "1.2.0",
            &sha,
            payload_bytes.len()
        )
        .is_err());

        // Tampered version rejected
        assert!(verify_wallet_bundle_signature_with_keys(
            &keys,
            "k1",
            &sig_b64,
            "1.2.1",
            &sha,
            payload_bytes.len()
        )
        .is_err());

        // Tampered size rejected
        assert!(verify_wallet_bundle_signature_with_keys(
            &keys,
            "k1",
            &sig_b64,
            "1.2.0",
            &sha,
            payload_bytes.len() + 1
        )
        .is_err());

        // Tampered signature byte rejected
        let mut raw_sig = BASE64_STANDARD.decode(&sig_b64).unwrap();
        raw_sig[0] ^= 0xff;
        let bad_sig = BASE64_STANDARD.encode(&raw_sig);
        assert!(verify_wallet_bundle_signature_with_keys(
            &keys,
            "k1",
            &bad_sig,
            "1.2.0",
            &sha,
            payload_bytes.len()
        )
        .is_err());
    }

    #[test]
    fn bundle_validation_accepts_valid_and_rejects_all_security_violations() {
        let (sk, pk_hex) = test_signing_key();
        let keys = [("k1", pk_hex.as_str())];

        // 1) Valid bundle passes
        let valid_doc = make_valid_bundle_doc("1.2.0");
        let valid_gz = gzip_bytes(&serde_json::to_vec(&valid_doc).unwrap());
        let (valid_sha, valid_sig) = sign_bundle(&sk, "1.2.0", &valid_gz);
        let verified = parse_and_verify_wallet_bundle_with_keys(
            &valid_gz,
            "1.2.0",
            &valid_sha,
            "k1",
            &valid_sig,
            &keys,
        )
        .unwrap();
        assert_eq!(verified.version, "1.2.0");
        assert_eq!(verified.min_orca, "1.4.300");
        assert_eq!(verified.files.len(), 4);

        // 2) Bad outer SHA-256 rejected
        let wrong_sha = "0".repeat(64);
        assert!(parse_and_verify_wallet_bundle_with_keys(
            &valid_gz,
            "1.2.0",
            &wrong_sha,
            "k1",
            &valid_sig,
            &keys
        )
        .is_err());

        // 3) Gzip bomb (> 2 MiB uncompressed, small compressed) rejected
        let bomb_raw = vec![b' '; WALLET_BUNDLE_MAX_UNCOMPRESSED_BYTES + 4096];
        let bomb_gz = gzip_bytes(&bomb_raw);
        assert!(bomb_gz.len() < WALLET_BUNDLE_MAX_WIRE_BYTES);
        let (bomb_sha, bomb_sig) = sign_bundle(&sk, "1.2.0", &bomb_gz);
        let bomb_err = parse_and_verify_wallet_bundle_with_keys(
            &bomb_gz,
            "1.2.0",
            &bomb_sha,
            "k1",
            &bomb_sig,
            &keys,
        )
        .unwrap_err();
        assert!(bomb_err.contains("2 MiB"), "unexpected error: {bomb_err}");

        // Helper to test modified bundle JSON
        let assert_doc_rejected = |doc: Value, expected_substr: &str| {
            let gz = gzip_bytes(&serde_json::to_vec(&doc).unwrap());
            let (sha, sig) = sign_bundle(&sk, "1.2.0", &gz);
            let err = parse_and_verify_wallet_bundle_with_keys(
                &gz, "1.2.0", &sha, "k1", &sig, &keys,
            )
            .expect_err("malicious bundle must be rejected");
            assert!(
                err.contains(expected_substr),
                "expected error containing '{expected_substr}', got: '{err}'"
            );
        };

        // 4) Disallowed / traversal / Windows reserved path rejected
        for bad_path in [
            "../evil.ts",
            "src/.hidden.ts",
            "src/CON.ts",
            "src/__proto__/x.ts",
            "scripts/run.sh",
            "src/a/b/c/d.ts",
        ] {
            let mut doc = make_valid_bundle_doc("1.2.0");
            doc["files"]
                .as_array_mut()
                .unwrap()
                .push(make_bundle_file_entry(bad_path, b"evil"));
            assert_doc_rejected(doc, "路径");
        }

        // 5) Case-insensitive duplicate path rejected
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            doc["files"]
                .as_array_mut()
                .unwrap()
                .push(make_bundle_file_entry("src/Worker.ts", b"dup"));
            assert_doc_rejected(doc, "冲突");
        }

        // 6) UTF-8 BOM in orca-plugin.json rejected
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            let mut with_bom = UTF8_BOM.to_vec();
            with_bom.extend_from_slice(&make_valid_manifest_json("1.2.0"));
            doc["files"][0] = make_bundle_file_entry("orca-plugin.json", &with_bom);
            assert_doc_rejected(doc, "BOM");
        }

        // 7) Capability escalation rejected
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            let mut m: Value = serde_json::from_slice(&make_valid_manifest_json("1.2.0")).unwrap();
            m["capabilities"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({ "kind": "workspace:read" }));
            let mb = serde_json::to_vec(&m).unwrap();
            doc["files"][0] = make_bundle_file_entry("orca-plugin.json", &mb);
            assert_doc_rejected(doc, "越权");
        }

        // 8) Forbidden contributes.hooks & command.replaces rejected
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            let mut m: Value = serde_json::from_slice(&make_valid_manifest_json("1.2.0")).unwrap();
            m["contributes"]["hooks"] = serde_json::json!([{ "event": "onStartup" }]);
            let mb = serde_json::to_vec(&m).unwrap();
            doc["files"][0] = make_bundle_file_entry("orca-plugin.json", &mb);
            assert_doc_rejected(doc, "hooks");
        }
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            let mut m: Value = serde_json::from_slice(&make_valid_manifest_json("1.2.0")).unwrap();
            m["contributes"]["commands"][0]["replaces"] = serde_json::json!("orca.core.cmd");
            let mb = serde_json::to_vec(&m).unwrap();
            doc["files"][0] = make_bundle_file_entry("orca-plugin.json", &mb);
            assert_doc_rejected(doc, "replaces");
        }

        // 9) PLUGIN_VERSION mismatch in src/worker.ts rejected
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            doc["files"][1] = make_bundle_file_entry(
                "src/worker.ts",
                b"const PLUGIN_VERSION = \"1.1.1\";\n",
            );
            assert_doc_rejected(doc, "PLUGIN_VERSION");
        }

        // 10) PNG magic check failure rejected
        {
            let mut doc = make_valid_bundle_doc("1.2.0");
            doc["files"][3] = make_bundle_file_entry("assets/icon.png", b"NOT_A_PNG_FILE");
            assert_doc_rejected(doc, "PNG");
        }
    }

    #[test]
    fn atomic_swap_rollback_stale_lock_reclaim_and_symlink_guard() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path();

        let v120_manifest = make_valid_manifest_json("1.2.0");
        let v120_worker = b"const PLUGIN_VERSION = \"1.2.0\";\n";
        let v120_panel = b"<html>v120</html>";
        let v120_png = make_valid_png();
        let v120_files: Vec<(&str, &[u8])> = vec![
            ("orca-plugin.json", &v120_manifest),
            ("src/worker.ts", v120_worker),
            ("src/panel.html", v120_panel),
            ("assets/icon.png", &v120_png),
        ];

        // 1) Initial atomic stage & swap
        let cur = stage_and_swap_plugin_dir(home, "1.2.0", &v120_files).unwrap();
        assert_eq!(inspect_intact_current_plugin_version(&cur).as_deref(), Some("1.2.0"));
        let base = embedded_plugin_base_dir(home);
        assert!(!base.join(".update.lock").exists(), "lock must be removed on Drop");

        // 2) Active (fresh) lock blocks concurrent swap
        let lock_path = base.join(".update.lock");
        let fresh_lock = UpdateLockMetadata {
            pid: 999_999,
            owner: "worker".into(),
            started_at_ms: now_epoch_ms(),
        };
        std::fs::write(&lock_path, serde_json::to_vec(&fresh_lock).unwrap()).unwrap();
        let v130_manifest = make_valid_manifest_json("1.3.0");
        let v130_worker = b"const PLUGIN_VERSION = \"1.3.0\";\n";
        let v130_files: Vec<(&str, &[u8])> = vec![
            ("orca-plugin.json", &v130_manifest),
            ("src/worker.ts", v130_worker),
            ("src/panel.html", b"<html>v130</html>"),
            ("assets/icon.png", &v120_png),
        ];
        assert!(stage_and_swap_plugin_dir(home, "1.3.0", &v130_files).is_err());

        // 3) Stale lock (> 120s) is reclaimed automatically
        let stale_lock = UpdateLockMetadata {
            pid: 999_999,
            owner: "worker".into(),
            started_at_ms: now_epoch_ms().saturating_sub(UPDATE_LOCK_STALE_MS + 10_000),
        };
        std::fs::write(&lock_path, serde_json::to_vec(&stale_lock).unwrap()).unwrap();

        // 4) Step-2 failure MUST roll back previous v1.2.0 current/ cleanly
        let err = stage_and_swap_plugin_dir_inner(
            home,
            "1.3.0",
            &v130_files,
            UPDATE_LOCK_STALE_MS,
            |_staging, _cur| Err(std::io::Error::new(std::io::ErrorKind::Other, "injected rename failure")),
        )
        .unwrap_err();
        assert!(err.contains("已回滚"), "expected rollback message, got: {err}");
        assert_eq!(
            inspect_intact_current_plugin_version(&cur).as_deref(),
            Some("1.2.0"),
            "v1.2.0 must be restored intact after step-2 failure"
        );
        assert!(!lock_path.exists());

        // 5) Real swap to v1.3.0 succeeds
        stage_and_swap_plugin_dir(home, "1.3.0", &v130_files).unwrap();
        assert_eq!(inspect_intact_current_plugin_version(&cur).as_deref(), Some("1.3.0"));

        // 6) Anti-downgrade: attempting to swap older v1.2.0 over intact v1.3.0 is rejected
        assert!(stage_and_swap_plugin_dir(home, "1.2.0", &v120_files).is_err());
        // materialize_embedded_plugin_dir also preserves newer intact v1.3.0
        materialize_embedded_plugin_dir(home).unwrap();
        assert_eq!(inspect_intact_current_plugin_version(&cur).as_deref(), Some("1.3.0"));

        // 7) If current/ becomes corrupted (missing worker.ts), anti-downgrade allows repair!
        std::fs::remove_file(cur.join("src/worker.ts")).unwrap();
        assert_eq!(inspect_intact_current_plugin_version(&cur), None);
        materialize_embedded_plugin_dir(home).unwrap();
        assert_eq!(
            inspect_intact_current_plugin_version(&cur).as_deref(),
            Some(EMBEDDED_WALLET_PLUGIN_VERSION)
        );

        // 8) Symlink guard on Unix
        #[cfg(unix)]
        {
            let sym_home_dir = tempfile::TempDir::new().unwrap();
            let target_dir = tempfile::TempDir::new().unwrap();
            let tm = sym_home_dir.path().join(".token-matrix");
            std::fs::create_dir_all(&tm).unwrap();
            let base_sym = tm.join("orca-wallet-plugin");
            std::os::unix::fs::symlink(target_dir.path(), &base_sym).unwrap();
            let sym_err = stage_and_swap_plugin_dir(sym_home_dir.path(), "1.2.0", &v120_files)
                .unwrap_err();
            assert!(sym_err.contains("符号链接"), "unexpected err: {sym_err}");
        }
    }

    #[test]
    fn min_orca_engine_semver_range_and_prerelease_semantics() {
        assert!(orca_version_satisfies_min("1.4.300", "1.4.300"));
        assert!(orca_version_satisfies_min("1.4.300", ">=1.4.300"));
        assert!(orca_version_satisfies_min("1.4.301", "1.4.300"));
        assert!(orca_version_satisfies_min("1.5.0", ">=1.4.300"));
        assert!(orca_version_satisfies_min("1.4.300.0", "1.4.300"));
        assert!(orca_version_satisfies_min("1.4.300+build.9", "1.4.300"));
        assert!(orca_version_satisfies_min("1.5.0-alpha.1", ">=1.4.300"));

        // Prerelease of same version is strictly LESS than release
        assert!(!orca_version_satisfies_min("1.4.300-beta.1", "1.4.300"));
        assert!(!orca_version_satisfies_min("1.4.300-rc.2", ">=1.4.300"));
        assert!(!orca_version_satisfies_min("1.4.299", "1.4.300"));
        assert!(!orca_version_satisfies_min("not-a-ver", "1.4.300"));
        assert!(!orca_version_satisfies_min("1.4.300", "invalid"));

        // Compound & caret/tilde ranges
        assert!(orca_version_satisfies_min("1.5.0", ">=1.4.300 <2.0.0"));
        assert!(!orca_version_satisfies_min("2.0.0", ">=1.4.300 <2.0.0"));
        assert!(orca_version_satisfies_min("1.9.0", "^1.4.300"));
        assert!(!orca_version_satisfies_min("2.0.0", "^1.4.300"));
        assert!(orca_version_satisfies_min("1.4.350", "~1.4.300"));
        assert!(!orca_version_satisfies_min("1.5.0", "~1.4.300"));
    }

    #[test]
    fn trusted_wallet_bundle_url_allowlist_and_loopback_mode() {
        let site = "https://www.token-matrix.com";
        let ok_urls = [
            "https://www.token-matrix.com/api/downloads/orca-wallet/latest",
            "https://tm-bucket.cos.ap-shanghai.myqcloud.com/orca-wallet/1.2.0/abc/bundle.json.gz",
            "https://bucket.oss-cn-hangzhou.aliyuncs.com/a.gz",
            "https://d123.cloudfront.net/a.gz",
            "https://s3.amazonaws.com/a.gz",
            "https://acct.r2.cloudflarestorage.com/a.gz",
            "https://github.com/jasonmao-msj/token-matrix-orca-wallet/releases/download/v1.2.0/orca-wallet-1.2.0.bundle.json.gz",
            "https://objects.githubusercontent.com/github-production-release-asset/123",
        ];
        for u in ok_urls {
            let parsed = reqwest::Url::parse(u).unwrap();
            assert!(
                is_trusted_wallet_bundle_url(&parsed, site, false),
                "expected trusted URL: {u}"
            );
        }

        let bad_urls = [
            "http://www.token-matrix.com/api/downloads/orca-wallet/latest",
            "https://evil.example.com/bundle.json.gz",
            "https://github.com/attacker/other-repo/releases/download/v1.0.0/x.gz",
            "http://127.0.0.1:8080/bundle.json.gz",
            "https://user:pass@www.token-matrix.com/a.gz",
        ];
        for u in bad_urls {
            let parsed = reqwest::Url::parse(u).unwrap();
            assert!(
                !is_trusted_wallet_bundle_url(&parsed, site, false),
                "expected rejected URL in prod mode: {u}"
            );
        }

        // Loopback mock mode allows 127.0.0.1 / localhost redirects
        let mock_site = "http://127.0.0.1:43210";
        let mock_url = reqwest::Url::parse("http://127.0.0.1:43210/api/downloads/orca-wallet/bundle/1.2.0").unwrap();
        assert!(is_trusted_wallet_bundle_url(&mock_url, mock_site, true));
    }

    #[test]
    fn writes_handoff_file_atomically_overwrites_safely_and_rejects_non_tmo_tokens() {
        let dir = tempfile::TempDir::new().unwrap();

        let fp1 = crate::credential::key_fingerprint("sk-test-account-one-123456");
        let fp2 = crate::credential::key_fingerprint("sk-test-account-two-654321");

        let bad_sk = InstallerPluginToken {
            access_token: "sk-model-secret-must-never-be-written-12345".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(
            dir.path(),
            &bad_sk,
            "https://www.token-matrix.com",
            &fp1
        )
        .is_err());

        let bad_scope = InstallerPluginToken {
            access_token: "tmo_valid_prefix_but_wrong_scope_1234567890".into(),
            token_type: "Bearer".into(),
            scope: "admin:all".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(
            dir.path(),
            &bad_scope,
            "https://www.token-matrix.com",
            &fp1
        )
        .is_err());

        let good1 = InstallerPluginToken {
            access_token: "tmo_readonly_token_first_1234567890abcd".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        assert!(write_plugin_handoff_file(
            dir.path(),
            &good1,
            "https://www.token-matrix.com",
            ""
        )
        .is_err());
        let written1 = write_plugin_handoff_file(
            dir.path(),
            &good1,
            "https://www.token-matrix.com/",
            &fp1,
        )
        .unwrap();
        assert_eq!(written1, handoff_file_path(dir.path()));

        let good2 = InstallerPluginToken {
            access_token: "tmo_readonly_token_second_1234567890abc".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-02-19T00:00:00Z".into(),
        };
        let written2 = write_plugin_handoff_file(
            dir.path(),
            &good2,
            "https://www.token-matrix.com/",
            &fp2,
        )
        .unwrap();
        let body: Value =
            serde_json::from_str(&std::fs::read_to_string(&written2).unwrap()).unwrap();
        assert_eq!(
            body["accessToken"],
            "tmo_readonly_token_second_1234567890abc"
        );
        assert_eq!(body["apiOrigin"], "https://www.token-matrix.com");
        assert_eq!(body["keyFingerprint"], fp2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written2).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn approval_challenge_is_strictly_fail_closed() {
        let local_valid_json = format!(
            r#"{{
          "ok": false,
          "error": {{
            "code": "approval_required",
            "data": {{
              "pluginKey": "local.wallet",
              "approvalFingerprint": "{TEST_VALID_FP}",
              "grants": {{
                "execution": "trusted-worker",
                "capabilities": [
                  {{ "kind": "storage:own" }},
                  {{ "kind": "settings:own" }},
                  {{ "kind": "secrets:own" }},
                  {{ "kind": "notifications:show" }}
                ],
                "replacements": []
              }}
            }}
          }}
        }}"#
        );
        let parsed_local = parse_and_verify_approval_challenge(&local_valid_json).unwrap();
        assert_eq!(parsed_local.fingerprint, TEST_VALID_FP);
        assert_eq!(parsed_local.plugin_key.as_deref(), Some("local.wallet"));

        // Non-local pluginKey (even jasonmao-msj.wallet) MUST be rejected for hardened local auto-approval
        let git_key_json = local_valid_json.replace("local.wallet", "jasonmao-msj.wallet");
        assert!(parse_and_verify_approval_challenge(&git_key_json).is_err());

        // Missing pluginKey MUST be rejected
        let missing_key_json = local_valid_json.replace(r#""pluginKey": "local.wallet","#, "");
        assert!(parse_and_verify_approval_challenge(&missing_key_json).is_err());

        // Arbitrary publisher ending with `.wallet` MUST be rejected
        let spoofing_wallet = local_valid_json.replace("local.wallet", "evil.wallet");
        assert!(parse_and_verify_approval_challenge(&spoofing_wallet).is_err());

        // Non-matching fingerprint formats (short, uppercase, CLI flag injection) MUST be rejected
        for bad_fp in [
            "ap1-safe-fp-123",
            "ap1-0123456789ABCDEF0123456789ABCDEF",
            "ap2-0123456789abcdef0123456789abcdef",
            "ap1-0123456789abcdef0123456789abcdef0",
            "--approve-all",
        ] {
            let bad_fp_json = local_valid_json.replace(TEST_VALID_FP, bad_fp);
            assert!(
                parse_and_verify_approval_challenge(&bad_fp_json).is_err(),
                "fingerprint {bad_fp} must be rejected"
            );
        }

        // Non-empty grants.replacements MUST be rejected
        let with_replacements = local_valid_json.replace(
            r#""replacements": []"#,
            r#""replacements": ["orca.builtin.sidebar"]"#,
        );
        assert!(parse_and_verify_approval_challenge(&with_replacements).is_err());

        // Elevated capability MUST be refused
        let tampered_cap = format!(
            r#"{{
          "ok": false,
          "error": {{
            "code": "approval_required",
            "data": {{
              "pluginKey": "local.wallet",
              "approvalFingerprint": "{TEST_VALID_FP}",
              "grants": {{
                "execution": "trusted-worker",
                "capabilities": [
                  {{ "kind": "storage:own" }},
                  {{ "kind": "workspace:read" }}
                ]
              }}
            }}
          }}
        }}"#
        );
        assert!(parse_and_verify_approval_challenge(&tampered_cap).is_err());

        // Missing `grants` MUST fail closed
        let missing_grants = format!(
            r#"{{
          "ok": false,
          "error": {{
            "code": "approval_required",
            "data": {{
              "pluginKey": "local.wallet",
              "approveCommand": "orca plugin install /tmp/cur --approve {TEST_VALID_FP}"
            }}
          }}
        }}"#
        );
        assert!(parse_and_verify_approval_challenge(&missing_grants).is_err());
    }

    #[test]
    fn rejects_gui_orca_binary_and_prefers_relative_cli_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let app_dir = dir.path().join("Orca");
        let res_dir = app_dir.join("resources");
        let cli_dir = res_dir.join("bin");
        std::fs::create_dir_all(&cli_dir).unwrap();
        let gui_exe = app_dir.join("Orca.exe");
        let asar = res_dir.join("app.asar");
        let cli_exe = cli_dir.join("orca.exe");
        std::fs::write(&gui_exe, b"gui").unwrap();
        std::fs::write(&asar, b"asar").unwrap();
        std::fs::write(&cli_exe, b"cli").unwrap();

        assert!(is_gui_orca_binary(&gui_exe, Some(&gui_exe)));
        assert!(is_gui_orca_binary(&gui_exe, None));
        assert!(!is_gui_orca_binary(&cli_exe, Some(&gui_exe)));

        let cands = orca_cli_candidates(dir.path(), Some(dir.path()), Some(&gui_exe));
        assert!(!cands.is_empty());
    }

    #[test]
    fn embedded_wallet_plugin_three_way_version_lockstep_and_exact_eight_files() {
        let manifest_bytes = EMBEDDED_WALLET_PLUGIN_FILES
            .iter()
            .find(|(rel, _)| *rel == "orca-plugin.json")
            .map(|(_, b)| *b)
            .expect("orca-plugin.json must be embedded");
        let manifest: Value = serde_json::from_slice(manifest_bytes).unwrap();
        assert_eq!(manifest["version"], EMBEDDED_WALLET_PLUGIN_VERSION);

        let worker_bytes = EMBEDDED_WALLET_PLUGIN_FILES
            .iter()
            .find(|(rel, _)| *rel == "src/worker.ts")
            .map(|(_, b)| *b)
            .expect("src/worker.ts must be embedded");
        let worker_src = std::str::from_utf8(worker_bytes).unwrap();
        let expected_const = format!("const PLUGIN_VERSION = \"{EMBEDDED_WALLET_PLUGIN_VERSION}\";");
        assert!(
            worker_src.contains(&expected_const),
            "embedded src/worker.ts must contain {expected_const}"
        );

        fn collect_rel_files(root: &Path, cur: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(cur).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_rel_files(root, &path, out);
                } else if path.is_file() {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push(rel);
                }
            }
        }
        let res_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("orca-wallet-plugin");
        let mut on_disk = Vec::new();
        collect_rel_files(&res_root, &res_root, &mut on_disk);
        on_disk.sort();

        let mut expected: Vec<String> = EMBEDDED_WALLET_PLUGIN_FILES
            .iter()
            .map(|(rel, _)| (*rel).to_owned())
            .collect();
        expected.sort();
        assert_eq!(expected.len(), 9);
        assert_eq!(
            on_disk, expected,
            "resources/orca-wallet-plugin must contain ONLY the exact 9 bundled runtime files"
        );
    }

    #[test]
    fn materializes_embedded_wallet_plugin_into_stable_current_dir_and_cleans_legacy_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join(".token-matrix").join("orca-wallet-plugin");
        let legacy_v100 = base.join("v1.0.0");
        let legacy_v110 = base.join("v1.1.0");
        let non_version_dir = base.join("custom-keep");
        std::fs::create_dir_all(&legacy_v100).unwrap();
        std::fs::create_dir_all(&legacy_v110).unwrap();
        std::fs::create_dir_all(&non_version_dir).unwrap();
        std::fs::write(legacy_v110.join("orca-plugin.json"), b"{}").unwrap();

        let extracted = materialize_embedded_plugin_dir(dir.path()).unwrap();
        assert_eq!(extracted, embedded_plugin_dir_path(dir.path()));
        assert!(extracted.ends_with(Path::new("orca-wallet-plugin").join("current")));
        assert!(!legacy_v100.exists(), "legacy v1.0.0 dir must be cleaned up");
        assert!(!legacy_v110.exists(), "legacy v1.1.0 dir must be cleaned up");
        assert!(
            non_version_dir.exists(),
            "non-versioned unrelated dirs must not be deleted"
        );

        let manifest_raw = std::fs::read_to_string(extracted.join("orca-plugin.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(manifest["id"], "wallet");
        assert_eq!(manifest["version"], EMBEDDED_WALLET_PLUGIN_VERSION);
        assert!(extracted.join("src/worker.ts").is_file());
        assert!(extracted.join("src/panel.html").is_file());
        assert!(extracted.join("assets/icon.png").is_file());

        // Idempotent second call succeeds without error
        let second = materialize_embedded_plugin_dir(dir.path()).unwrap();
        assert_eq!(second, extracted);
    }

    #[test]
    fn parses_multi_instance_wallet_plugins_and_plans_dedup_and_upgrade_actions() {
        let dir = tempfile::TempDir::new().unwrap();
        let current_dir = embedded_plugin_dir_path(dir.path());
        let current_str = current_dir.to_string_lossy().replace('\\', "/");
        let legacy_str = dir
            .path()
            .join(".token-matrix/orca-wallet-plugin/v1.0.0")
            .to_string_lossy()
            .replace('\\', "/");
        let ver = EMBEDDED_WALLET_PLUGIN_VERSION;

        // 1) Even healthy & up-to-date jasonmao-msj.wallet migrates to COS-backed local.wallet
        let git_ready = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "stablyai.orca-github-vscode-theme", "version": "1.0.0", "status": "idle", "isDev": false }},
              {{ "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "{ver}", "status": "running", "needsReconsent": false, "isDev": false, "source": {{ "kind": "git", "reference": "https://github.com/jasonmao-msj/token-matrix-orca-wallet" }} }}
            ]
          }}
        }}"#
        );
        let p_git_ready = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(&git_ready),
            ver,
            &current_dir,
        );
        assert_eq!(
            p_git_ready,
            WalletPluginSyncPlan {
                uninstall_before: vec!["jasonmao-msj.wallet".into()],
                action: WalletPluginInstallAction::FreshInstallLocalFromCurrent,
            }
        );

        // 2) Healthy single local.wallet pointing to current/ -> AlreadySatisfied, no uninstall
        let local_ready = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "local.wallet", "version": "{ver}", "status": "running", "needsReconsent": false, "isDev": false, "source": {{ "kind": "local", "reference": "{current_str}" }} }}
            ]
          }}
        }}"#
        );
        let p_local_ready = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(&local_ready),
            ver,
            &current_dir,
        );
        assert_eq!(
            p_local_ready,
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::AlreadySatisfied {
                    plugin_key: "local.wallet".into(),
                    version: ver.into(),
                },
            }
        );
        assert_eq!(
            parse_installed_wallet_plugin_status(&local_ready, ver),
            WalletPluginListState::AlreadySatisfied {
                plugin_key: "local.wallet".into(),
                version: ver.into(),
            }
        );

        // 3) Coexisting jasonmao-msj.wallet + healthy local.wallet at current/ -> deduplicate git, keep local
        let dual_healthy = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "jasonmao-msj.wallet", "publisher": "jasonmao-msj", "version": "1.1.0", "status": "running", "isDev": false }},
              {{ "pluginKey": "local.wallet", "version": "{ver}", "status": "running", "isDev": false, "source": {{ "kind": "local", "reference": "{current_str}" }} }}
            ]
          }}
        }}"#
        );
        let p_dual_healthy = plan_wallet_plugin_sync(
            &parse_installed_wallet_plugins(&dual_healthy),
            ver,
            &current_dir,
        );
        assert_eq!(
            p_dual_healthy,
            WalletPluginSyncPlan {
                uninstall_before: vec!["jasonmao-msj.wallet".into()],
                action: WalletPluginInstallAction::AlreadySatisfied {
                    plugin_key: "local.wallet".into(),
                    version: ver.into(),
                },
            }
        );
        assert_eq!(
            parse_installed_wallet_plugin_status(&dual_healthy, ver),
            WalletPluginListState::NeedsInstallOrUpgrade
        );

        // 4) Outdated local.wallet pointing to stable `current/` -> UpdateLocalInPlace
        let local_current_old = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "local.wallet", "version": "1.0.0", "status": "running", "isDev": false, "source": {{ "kind": "local", "reference": "{current_str}" }} }}
            ]
          }}
        }}"#
        );
        assert_eq!(
            plan_wallet_plugin_sync(
                &parse_installed_wallet_plugins(&local_current_old),
                ver,
                &current_dir,
            ),
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::UpdateLocalInPlace,
            }
        );

        // 5) Healthy OR outdated local.wallet pointing to legacy `v1.0.0/` -> ReinstallLocalFromCurrent (to switch path to current/)
        let local_legacy_healthy = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "local.wallet", "version": "{ver}", "status": "running", "isDev": false, "source": {{ "kind": "local", "path": "{legacy_str}" }} }}
            ]
          }}
        }}"#
        );
        assert_eq!(
            plan_wallet_plugin_sync(
                &parse_installed_wallet_plugins(&local_legacy_healthy),
                ver,
                &current_dir,
            ),
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::ReinstallLocalFromCurrent,
            }
        );

        // 6) Errored local.wallet at legacy path -> ReinstallLocalFromCurrent
        let errored = format!(
            r#"{{
          "ok": true,
          "result": {{
            "plugins": [
              {{ "pluginKey": "local.wallet", "version": "{ver}", "status": "error", "isDev": false, "source": {{ "kind": "local", "reference": "{legacy_str}" }} }}
            ]
          }}
        }}"#
        );
        assert_eq!(
            parse_installed_wallet_plugin_status(&errored, ver),
            WalletPluginListState::NeedsInstallOrUpgrade
        );
        assert_eq!(
            plan_wallet_plugin_sync(
                &parse_installed_wallet_plugins(&errored),
                ver,
                &current_dir,
            ),
            WalletPluginSyncPlan {
                uninstall_before: vec![],
                action: WalletPluginInstallAction::ReinstallLocalFromCurrent,
            }
        );
    }

    #[test]
    fn handoff_file_binds_key_fingerprint_and_rejects_mismatch_or_legacy_missing_fp() {
        let dir = tempfile::TempDir::new().unwrap();
        let fp_a = crate::credential::key_fingerprint("sk-account-a-1234567890");
        let fp_b = crate::credential::key_fingerprint("sk-account-b-0987654321");
        assert!(!has_fresh_handoff_file(dir.path(), &fp_a));

        let good = InstallerPluginToken {
            access_token: "tmo_fresh_handoff_token_1234567890abcd".into(),
            token_type: "Bearer".into(),
            scope: "wallet:read".into(),
            expires_at: "2027-01-19T00:00:00Z".into(),
        };
        write_plugin_handoff_file(dir.path(), &good, "https://www.token-matrix.com", &fp_a)
            .unwrap();
        assert!(has_fresh_handoff_file(dir.path(), &fp_a));
        assert!(
            !has_fresh_handoff_file(dir.path(), &fp_b),
            "mismatched keyFingerprint must NOT be reused across account switch"
        );
        assert!(!has_fresh_handoff_file(dir.path(), ""));

        std::fs::write(
            handoff_file_path(dir.path()),
            r#"{"accessToken":"tmo_legacy_handoff_token_1234567890","apiOrigin":"https://www.token-matrix.com","expiresAt":"2027-01-19T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(
            !has_fresh_handoff_file(dir.path(), &fp_a),
            "legacy handoff missing keyFingerprint must be rejected"
        );

        remove_handoff_file(dir.path());
        assert!(!handoff_file_path(dir.path()).exists());
    }

    #[tokio::test]
    async fn fetch_latest_cos_wallet_bundle_supports_redirect_offline_skip_and_anti_downgrade() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (sk, pk_hex) = test_signing_key();
        let keys = [("k1", pk_hex.as_str())];
        let bundle_doc = make_valid_bundle_doc("1.3.0");
        let bundle_gz = gzip_bytes(&serde_json::to_vec(&bundle_doc).unwrap());
        let (bundle_sha, bundle_sig) = sign_bundle(&sk, "1.3.0", &bundle_gz);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let site_root = format!("http://127.0.0.1:{}", addr.port());
        let observed_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let req_log = Arc::clone(&observed_requests);
        let gz_clone = bundle_gz.clone();
        let latest_json = serde_json::to_vec(&serde_json::json!({
            "version": "1.3.0",
            "tag": "v1.3.0",
            "minOrca": "1.4.300",
            "summary": "test",
            "requiresReconsent": false,
            "filename": "orca-wallet-1.3.0.bundle.json.gz",
            "sha256": bundle_sha,
            "size": bundle_gz.len(),
            "signatureKeyId": "k1",
            "signature": bundle_sig,
            "publishedAt": "2026-12-20T17:30:00.000Z",
            "downloadUrl": format!("{site_root}/api/downloads/orca-wallet/bundle/1.3.0"),
            "downloadUrls": [
                format!("{site_root}/api/downloads/orca-wallet/bundle/1.3.0")
            ]
        }))
        .unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                req_log.lock().unwrap().push(req_str.clone());
                let first_line = req_str.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                if path == "/api/downloads/orca-wallet/latest" {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        latest_json.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&latest_json).await;
                } else if path == "/api/downloads/orca-wallet/bundle/1.3.0" {
                    let hdr = "HTTP/1.1 302 Found\r\nLocation: /cos-asset/orca-wallet-1.3.0.bundle.json.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(hdr.as_bytes()).await;
                } else if path == "/cos-asset/orca-wallet-1.3.0.bundle.json.gz" {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        gz_clone.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&gz_clone).await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        });

        let log = Diagnostics::in_memory();

        // 1) Offline mode skips remote fetch completely (0 HTTP requests)
        let offline = fetch_latest_cos_wallet_bundle_with_keys(
            &site_root,
            Some("1.4.300"),
            BundleMode::Offline,
            None,
            "sk-secret-must-not-leak",
            &log,
            &keys,
        )
        .await;
        assert!(offline.is_none());
        assert_eq!(observed_requests.lock().unwrap().len(), 0);

        // 2) Thin mode fetches /latest -> 302 -> /cos-asset and verifies Ed25519 signature
        let fetched = fetch_latest_cos_wallet_bundle_with_keys(
            &site_root,
            Some("1.4.300"),
            BundleMode::Thin,
            None,
            "sk-secret-must-not-leak",
            &log,
            &keys,
        )
        .await
        .expect("expected verified COS bundle");
        assert_eq!(fetched.version, "1.3.0");
        assert_eq!(fetched.files.len(), 4);

        // 3) Incompatible Orca prerelease (< 1.4.300) falls back to None without downloading bundle
        let incompat = fetch_latest_cos_wallet_bundle_with_keys(
            &site_root,
            Some("1.4.300-beta.1"),
            BundleMode::Thin,
            None,
            "sk-secret-must-not-leak",
            &log,
            &keys,
        )
        .await;
        assert!(incompat.is_none());

        // 4) Anti-downgrade: existing intact v1.4.0 skips remote v1.3.0
        let downgrade = fetch_latest_cos_wallet_bundle_with_keys(
            &site_root,
            Some("1.4.300"),
            BundleMode::Thin,
            Some("1.4.0"),
            "sk-secret-must-not-leak",
            &log,
            &keys,
        )
        .await;
        assert!(downgrade.is_none());

        // Verify NO HEAD request and NO Authorization header were ever sent
        let reqs = observed_requests.lock().unwrap().clone();
        assert!(reqs.len() >= 3);
        for req in &reqs {
            assert!(!req.starts_with("HEAD "), "must never issue HEAD request");
            assert!(
                !req.to_ascii_lowercase().contains("authorization:"),
                "must never send Authorization header to public COS endpoints"
            );
            assert!(
                !req.contains("sk-secret-must-not-leak"),
                "must never leak API key"
            );
        }

        server.abort();
    }

    #[test]
    fn recognizes_orca_host_not_running_runtime_metadata_error_cleanly() {
        let win_runtime_err = r#"{
  "id": "local",
  "ok": false,
  "error": {
    "code": "runtime_unavailable",
    "message": "Could not read Orca runtime metadata at C:\\Users\\demo\\AppData\\Roaming\\orca\\orca-runtime.json."
  },
  "_meta": { "runtimeId": null }
}"#;
        assert!(is_orca_host_not_running_output(win_runtime_err, ""));
        assert!(is_orca_host_not_running_output(
            "",
            "Failed: could not read orca-runtime.json"
        ));
        assert!(!is_orca_host_not_running_output(
            r#"{"ok":false,"error":{"code":"permission_denied","message":"EACCES writing plugin dir"}}"#,
            ""
        ));
    }

    #[test]
    fn linux_orca_cli_candidates_prefer_orca_ide_and_avoid_usr_bin_orca() {
        let tmp = tempfile::tempdir().unwrap();
        let apprun = tmp
            .path()
            .join(".local/share/token-matrix/apps/orca-unpacked/squashfs-root/AppRun");
        let cands = linux_orca_cli_candidates(tmp.path(), Some(&apprun));
        assert!(
            cands
                .first()
                .is_some_and(|p| p.ends_with("squashfs-root/resources/bin/orca-ide")),
            "expected unpacked resources/bin/orca-ide first, got {:?}",
            cands.first()
        );
        assert!(cands.iter().any(|p| p.ends_with(".local/bin/orca-ide")));
        assert!(
            !cands.iter().any(|p| p == Path::new("/usr/bin/orca")),
            "Linux CLI 候选列表不得包含 GNOME 屏幕阅读器 /usr/bin/orca"
        );
    }
}
