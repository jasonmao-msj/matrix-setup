//! `tm-media` 本地脱敏环形黑匣子（`~/.token-matrix/blackbox/tm-media.ndjson`）。
//!
//! 设计约束：
//! - 严格对齐 `feedback-wire-contract.md` §1 Schema（单行 NDJSON）；
//! - 结构上彻底不包含 `prompt`、`text`、`negative_prompt`、任何密钥或完整本地文件路径；
//! - 支持 `TM_MEDIA_BLACKBOX_DIR` 覆盖目录便于测试隔离；
//! - Unix 目录 `0700`、文件 `0600`；超出 `256 KiB` 原子轮转到 `tm-media.previous.ndjson`（最多 1 份备份）；
//! - 所有 I/O 错误静默吞掉，绝不阻塞、报错或影响 MCP 主链路。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::credentials::Host;

pub const MAX_BLACKBOX_BYTES: u64 = 256 * 1024;
pub const CURRENT_FILENAME: &str = "tm-media.ndjson";
pub const PREVIOUS_FILENAME: &str = "tm-media.previous.ndjson";
pub const ENV_BLACKBOX_DIR: &str = "TM_MEDIA_BLACKBOX_DIR";

static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AssetMeta {
    pub count: usize,
    pub exts: Vec<String>,
    pub converted: bool,
    pub total_bytes: u64,
    pub local_err: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlackboxEvent {
    pub v: u8,
    pub ts: String,
    pub ver: String,
    pub host: Option<String>,
    pub tool: String,
    pub model: Option<String>,
    pub modality: Option<String>,
    pub op: Option<String>,
    pub ok: bool,
    pub stage: String,
    pub http_status: Option<u16>,
    pub error_class: Option<String>,
    pub error_code: Option<String>,
    pub short_ref: Option<String>,
    pub job_id: Option<String>,
    pub trace_id: Option<String>,
    pub cf_ray: Option<String>,
    pub elapsed_ms: u64,
    pub auto_continue: u32,
    pub asset_meta: Option<AssetMeta>,
    pub download_host: Option<String>,
}

impl BlackboxEvent {
    pub fn new(
        host: Option<Host>,
        tool: impl Into<String>,
        stage: impl Into<String>,
        ok: bool,
    ) -> Self {
        Self {
            v: 1,
            ts: utc_now_rfc3339_ms(),
            ver: env!("CARGO_PKG_VERSION").to_string(),
            host: host.map(|h| h.as_str().to_string()),
            tool: tool.into(),
            model: None,
            modality: None,
            op: None,
            ok,
            stage: stage.into(),
            http_status: None,
            error_class: None,
            error_code: None,
            short_ref: None,
            job_id: None,
            trace_id: None,
            cf_ray: None,
            elapsed_ms: 0,
            auto_continue: 0,
            asset_meta: None,
            download_host: None,
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.v = 1;
        if self.ts.trim().is_empty() {
            self.ts = utc_now_rfc3339_ms();
        } else {
            self.ts = sanitize_short_token(&self.ts, 40).unwrap_or_else(utc_now_rfc3339_ms);
        }
        self.ver = sanitize_short_token(&self.ver, 32)
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        self.host = self
            .host
            .as_deref()
            .and_then(|s| sanitize_short_token(s, 16));
        self.tool = sanitize_safe_field(&self.tool, 48).unwrap_or_else(|| "unknown".to_string());
        self.model = self
            .model
            .as_deref()
            .and_then(|s| sanitize_safe_field(s, 96));
        self.modality = self
            .modality
            .as_deref()
            .and_then(|s| sanitize_short_token(s, 24));
        self.op = self
            .op
            .as_deref()
            .and_then(|s| sanitize_safe_field(s, 64));
        self.stage = sanitize_safe_field(&self.stage, 48).unwrap_or_else(|| "unknown".to_string());
        self.error_class = self
            .error_class
            .as_deref()
            .and_then(|s| sanitize_short_token(s, 40));
        self.error_code = self
            .error_code
            .as_deref()
            .and_then(|s| sanitize_safe_field(s, 64));
        self.short_ref = self.short_ref.as_deref().and_then(sanitize_short_ref_token);
        self.job_id = self
            .job_id
            .as_deref()
            .and_then(|s| sanitize_short_token(s, 64));
        self.trace_id = self
            .trace_id
            .as_deref()
            .and_then(|s| sanitize_short_token(s, 96));
        self.cf_ray = self
            .cf_ray
            .as_deref()
            .and_then(|s| sanitize_short_token(s, 64));
        self.download_host = self
            .download_host
            .as_deref()
            .and_then(sanitize_host_value);
        self.asset_meta = self.asset_meta.map(|mut m| {
            let mut exts = Vec::with_capacity(m.exts.len().min(16));
            for raw_ext in &m.exts {
                if let Some(clean) = sanitize_ext_token(raw_ext) {
                    if exts.len() < 16 {
                        exts.push(clean);
                    }
                }
            }
            m.exts = exts;
            m.local_err = m
                .local_err
                .as_deref()
                .and_then(|s| sanitize_safe_field(s, 64));
            m
        });
        self
    }
}

pub fn utc_now_rfc3339_ms() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond()
    )
}

/// 仅从原始路径或文件名末尾提取小写 ASCII 扩展名（绝不保留目录、文件名或查询参数）。
pub fn extract_safe_ext_hint(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    loop {
        if s.len() >= 2
            && ((s.starts_with('"') && s.ends_with('"'))
                || (s.starts_with('\'') && s.ends_with('\'')))
        {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    let without_query = s.split(['?', '#']).next().unwrap_or(s);
    let base = without_query.rsplit(['/', '\\']).next().unwrap_or("");
    let (_, ext) = base.rsplit_once('.')?;
    sanitize_ext_token(ext)
}

/// 仅提取 URL 的 `host` 或非常规端口 `host:port`，彻底剥离 userinfo、path、query 与 fragment。
pub fn extract_safe_host(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let formatted = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    sanitize_host_value(&formatted)
}

pub fn sanitize_ext_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('.');
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
    {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .take(10)
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn sanitize_short_ref_token(raw: &str) -> Option<String> {
    let clean: String = raw
        .trim()
        .trim_start_matches('#')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(16)
        .collect();
    if clean.is_empty() || contains_forbidden_secret_or_path(&clean) {
        None
    } else {
        Some(clean)
    }
}

fn sanitize_host_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_forbidden_secret_or_path(trimmed) {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        .take(128)
        .collect();
    if clean.is_empty() || clean.starts_with(':') {
        None
    } else {
        Some(clean.to_ascii_lowercase())
    }
}

fn sanitize_short_token(raw: &str, max_len: usize) -> Option<String> {
    let single = strip_controls(raw);
    let trimmed = single.trim();
    if trimmed.is_empty() || contains_forbidden_secret_or_path(trimmed) {
        return None;
    }
    let clean: String = trimmed.chars().take(max_len).collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn sanitize_safe_field(raw: &str, max_len: usize) -> Option<String> {
    let single = strip_controls(raw);
    let trimmed = single.trim();
    if trimmed.is_empty() || contains_forbidden_secret_or_path(trimmed) {
        return None;
    }
    let clean: String = trimmed.chars().take(max_len).collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn strip_controls(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn contains_forbidden_secret_or_path(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    // 1. Secret prefixes / auth markers
    if lower.contains("sk-")
        || lower.contains("tmo_")
        || lower.contains("tm_oa_")
        || lower.contains("cak_")
        || lower.contains("bearer ")
        || lower.contains("ghp_")
        || lower.contains("aiza")
    {
        return true;
    }
    // 2. Local filesystem paths (POSIX / Windows / UNC / tilde / file://)
    if s.starts_with('/')
        || s.starts_with('\\')
        || s.starts_with("~/")
        || s.starts_with("~\\")
        || lower.starts_with("file:")
        || lower.contains("/users/")
        || lower.contains("/home/")
        || lower.contains("\\users\\")
        || s.contains("\\\\")
    {
        return true;
    }
    // Windows drive letter path like C:\ or D:/
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
        {
            return true;
        }
    }
    false
}

pub fn resolve_blackbox_dir() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var(ENV_BLACKBOX_DIR) {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    #[cfg(test)]
    {
        // Unit tests MUST explicitly set TM_MEDIA_BLACKBOX_DIR or TM_MEDIA_HOME
        // (or call `record_to_dir`) so `cargo test` never mutates the host's real ~/.token-matrix.
        if let Ok(custom_home) = std::env::var("TM_MEDIA_HOME") {
            let trimmed = custom_home.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join(".token-matrix")
                        .join("blackbox"),
                );
            }
        }
        None
    }
    #[cfg(not(test))]
    {
        crate::credentials::current_home_dir()
            .map(|home| home.join(".token-matrix").join("blackbox"))
    }
}

/// 静默写入一条脱敏事件至黑匣子；任何 I/O 或序列化错误均被吞掉，绝不阻塞或影响 MCP 主链路。
pub fn record(event: BlackboxEvent) {
    let Some(dir) = resolve_blackbox_dir() else {
        return;
    };
    let _ = record_to_dir(&dir, event);
}

/// 向指定目录原子追加一条脱敏事件并在超 `256 KiB` 时轮转到 `tm-media.previous.ndjson`。
pub fn record_to_dir(dir: &Path, event: BlackboxEvent) -> io::Result<()> {
    let safe_event = event.sanitized();
    let mut line = serde_json::to_string(&safe_event)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let line_bytes = line.as_bytes();

    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir_existed = dir.exists();
    if !dir_existed {
        fs::create_dir_all(dir)?;
    }
    ensure_dir_permissions(dir, !dir_existed);

    let current_path = dir.join(CURRENT_FILENAME);
    let previous_path = dir.join(PREVIOUS_FILENAME);

    let should_rotate = match fs::metadata(&current_path) {
        Ok(meta) => meta.len().saturating_add(line_bytes.len() as u64) > MAX_BLACKBOX_BYTES,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };

    if should_rotate {
        rotate_blackbox_file(&current_path, &previous_path)?;
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&current_path)?;
    file.write_all(line_bytes)?;
    file.flush()?;
    ensure_file_permissions(&current_path);
    Ok(())
}

fn rotate_blackbox_file(current: &Path, previous: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        match fs::remove_file(previous) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    fs::rename(current, previous)
}

#[cfg(unix)]
fn ensure_dir_permissions(dir: &Path, newly_created: bool) {
    use std::os::unix::fs::PermissionsExt;
    if newly_created {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        return;
    }
    // Only tighten group/other bits when owner write bit is already present,
    // so read-only test directories (e.g. 0o500) are never accidentally re-enabled.
    if let Ok(meta) = fs::metadata(dir) {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o200) != 0 && (mode & 0o077) != 0 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
}

#[cfg(not(unix))]
fn ensure_dir_permissions(_dir: &Path, _newly_created: bool) {}

#[cfg(unix)]
fn ensure_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o200) != 0 && (mode & 0o077) != 0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(not(unix))]
fn ensure_file_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tempfile::TempDir;

    #[test]
    fn writes_schema_compliant_ndjson_with_zero_secret_prompt_or_path_leak() {
        let tmp = TempDir::new().unwrap();
        let bb_dir = tmp.path().join("blackbox");

        let sample_mac_path = ["/Users", "demo", "Private Vacation", "IMG_001.HEIC"].join("/");
        let sample_win_path = ["C:", "Users", "demo", "Desktop", "private.heic"].join("\\");
        let fake_sk = ["sk", "fixture", "token", "99999999"].join("-");
        let fake_tmo = ["tmo", "fixture", "token", "88888888"].join("_");
        let fake_bearer = format!("{} {fake_tmo}", "Bearer");
        let fake_edge_url = format!(
            "https://{}:{}@media.token-matrix.com/secret/out.mp4?sig=abc",
            "demo", "pass"
        );
        let fake_evil_host = format!("evil.example/path?token={fake_sk}");

        let mut ev = BlackboxEvent::new(Some(Host::Claude), "media_generate", "edge_302_download", false);
        ev.model = Some("demo-video-v2".into());
        ev.modality = Some("video".into());
        ev.op = Some("video.image_to_video".into());
        ev.http_status = Some(502);
        ev.error_class = Some("upstream_5xx".into());
        ev.error_code = Some("EDGE_DOWNLOAD_TIMEOUT".into());
        ev.short_ref = Some("#M8A2F9".into());
        ev.job_id = Some("mj_01JTEST001".into());
        ev.trace_id = Some("tr_01TEST001".into());
        ev.cf_ray = Some("8f1a2b3c4d5e-LAX".into());
        ev.elapsed_ms = 41205;
        ev.auto_continue = 1;
        ev.asset_meta = Some(AssetMeta {
            count: 1,
            exts: vec![
                extract_safe_ext_hint(&format!("\"{sample_mac_path}\"")).unwrap(),
            ],
            converted: true,
            total_bytes: 3_821_904,
            local_err: None,
        });
        ev.download_host = extract_safe_host(&Url::parse(&fake_edge_url).unwrap());
        record_to_dir(&bb_dir, ev).unwrap();

        // Adversarial injection attempt: secrets, raw paths, and newlines must be stripped/dropped
        let mut bad = BlackboxEvent::new(Some(Host::Codex), "media_generate", "asset_path_clean", false);
        bad.model = Some(fake_sk.clone());
        bad.op = Some(fake_bearer.clone());
        bad.error_code = Some(format!("failed at {sample_mac_path}\ninjected"));
        bad.trace_id = Some(sample_win_path.clone());
        bad.download_host = Some(fake_evil_host);
        bad.asset_meta = Some(AssetMeta {
            count: 1,
            exts: vec!["../secret.png".into(), "HEIC".into()],
            converted: false,
            total_bytes: 0,
            local_err: Some(r"\\corp-nas\share\secret.png".into()),
        });
        record_to_dir(&bb_dir, bad).unwrap();

        let current_path = bb_dir.join(CURRENT_FILENAME);
        let raw = fs::read_to_string(&current_path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2, "must be strictly single-line NDJSON");

        // Zero secrets, zero prompts, zero raw local paths
        for forbidden in [
            fake_sk.as_str(),
            fake_tmo.as_str(),
            "Bearer",
            sample_mac_path.as_str(),
            sample_win_path.as_str(),
            "corp-nas",
            "demo:pass",
            "sig=abc",
            "Private Vacation",
            "\"prompt\"",
            "\"text\"",
            "\"negative_prompt\"",
        ] {
            assert!(
                !raw.contains(forbidden),
                "blackbox leaked forbidden token '{forbidden}': {raw}"
            );
        }

        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["v"], 1);
        assert!(first["ts"].as_str().unwrap().ends_with('Z'));
        assert_eq!(first["ver"], env!("CARGO_PKG_VERSION"));
        assert_eq!(first["host"], "claude");
        assert_eq!(first["tool"], "media_generate");
        assert_eq!(first["model"], "demo-video-v2");
        assert_eq!(first["modality"], "video");
        assert_eq!(first["op"], "video.image_to_video");
        assert_eq!(first["ok"], false);
        assert_eq!(first["stage"], "edge_302_download");
        assert_eq!(first["http_status"], 502);
        assert_eq!(first["error_class"], "upstream_5xx");
        assert_eq!(first["error_code"], "EDGE_DOWNLOAD_TIMEOUT");
        assert_eq!(first["short_ref"], "M8A2F9");
        assert_eq!(first["job_id"], "mj_01JTEST001");
        assert_eq!(first["trace_id"], "tr_01TEST001");
        assert_eq!(first["cf_ray"], "8f1a2b3c4d5e-LAX");
        assert_eq!(first["elapsed_ms"], 41205);
        assert_eq!(first["auto_continue"], 1);
        assert_eq!(first["asset_meta"]["count"], 1);
        assert_eq!(first["asset_meta"]["exts"], serde_json::json!(["heic"]));
        assert_eq!(first["asset_meta"]["converted"], true);
        assert_eq!(first["asset_meta"]["total_bytes"], 3_821_904);
        assert!(first["asset_meta"]["local_err"].is_null());
        assert_eq!(first["download_host"], "media.token-matrix.com");

        let second: Value = serde_json::from_str(lines[1]).unwrap();
        assert!(second["model"].is_null());
        assert!(second["op"].is_null());
        assert!(second["error_code"].is_null());
        assert!(second["trace_id"].is_null());
        assert!(second["download_host"].is_null());
        assert!(second["asset_meta"]["local_err"].is_null());
        assert_eq!(second["asset_meta"]["exts"], serde_json::json!(["heic"]));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&bb_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&current_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "blackbox dir must be 0700");
            assert_eq!(file_mode, 0o600, "blackbox file must be 0600");
        }
    }

    #[test]
    fn rotates_atomically_over_256kib_and_retains_at_most_one_backup() {
        let tmp = TempDir::new().unwrap();
        let bb_dir = tmp.path().join("blackbox");

        // Each event line is ~320 bytes; 1800 events (~576 KiB) forces >= 2 rotations
        for i in 0..1800u64 {
            let mut ev = BlackboxEvent::new(Some(Host::Grok), "media_generate", "completed", true);
            ev.model = Some(format!("demo-model-{i:04}"));
            ev.modality = Some("image".into());
            ev.op = Some("image.generate".into());
            ev.http_status = Some(200);
            ev.short_ref = Some(format!("R{i:05}"));
            ev.job_id = Some(format!("mj_{i:010}"));
            ev.trace_id = Some(format!("tr_{i:010}"));
            ev.cf_ray = Some(format!("ray-{i:08}-SJC"));
            ev.elapsed_ms = 1000 + i;
            record_to_dir(&bb_dir, ev).unwrap();
        }

        let current = bb_dir.join(CURRENT_FILENAME);
        let previous = bb_dir.join(PREVIOUS_FILENAME);
        assert!(current.exists(), "current ndjson must exist");
        assert!(previous.exists(), "previous rotated ndjson must exist");

        let cur_len = fs::metadata(&current).unwrap().len();
        let prev_len = fs::metadata(&previous).unwrap().len();
        assert!(cur_len > 0 && cur_len <= MAX_BLACKBOX_BYTES, "cur_len={cur_len}");
        assert!(prev_len > 0 && prev_len <= MAX_BLACKBOX_BYTES, "prev_len={prev_len}");

        // Ensure max 1 backup (only current + previous in dir)
        let entries: Vec<_> = fs::read_dir(&bb_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 2, "must retain only current + 1 previous backup");

        // Every line in both files must be valid JSON and preserve latest event
        let cur_raw = fs::read_to_string(&current).unwrap();
        let prev_raw = fs::read_to_string(&previous).unwrap();
        for line in prev_raw.lines().chain(cur_raw.lines()) {
            let v: Value = serde_json::from_str(line).expect("valid NDJSON line");
            assert_eq!(v["v"], 1);
        }
        let last: Value = serde_json::from_str(cur_raw.lines().last().unwrap()).unwrap();
        assert_eq!(last["short_ref"], "R01799");
    }

    #[test]
    fn silently_degrades_when_directory_is_unwritable_or_readonly() {
        let tmp = TempDir::new().unwrap();

        // 1. Cross-platform unwritable path: regular file blocking directory creation
        let blocker_file = tmp.path().join("not-a-dir");
        fs::write(&blocker_file, b"blocker").unwrap();
        let nested = blocker_file.join("blackbox");
        let ev = BlackboxEvent::new(Some(Host::Claude), "media_catalog", "completed", true);
        assert!(record_to_dir(&nested, ev.clone()).is_err());

        // 2. Unix read-only directory (0o500) must fail cleanly without panic or chmod override
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = tmp.path().join("readonly-blackbox");
            fs::create_dir_all(&ro_dir).unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();

            let res = record_to_dir(&ro_dir, ev);
            // Restore write permission before asserting so TempDir cleanup always succeeds
            let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700));
            // Note: running as uid 0 (root) bypasses DAC 0o500; only assert Err when non-root
            let is_root = fs::metadata(&ro_dir)
                .ok()
                .map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    m.uid() == 0
                })
                .unwrap_or(false);
            if !is_root {
                assert!(res.is_err(), "readonly dir must fail cleanly without mutating mode");
            }
        }
    }
}
