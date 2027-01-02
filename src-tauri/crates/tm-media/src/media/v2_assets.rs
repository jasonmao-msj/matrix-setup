//! v2 本地素材清洗、预处理、64KB 流式 SHA-256 去重与预签名 R2 流式直传。
//!
//! 设计约束：
//! - 严禁 `fs::read` 整文件进内存，所有哈希计算与 R2 `PUT` 均采用流式 I/O。
//! - 清洗 Windows 拖拽引号与 POSIX 反斜杠空格转义，允许普通文件 symlink，严禁 UNC 网络路径。
//! - R2 预签名 `PUT` 绝不携带 `Authorization`、`X-Api-Key` 或任何 `X-TM-*` 请求头。

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::blocking::{Body, Client};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{
    detect_media_format, has_windows_drive_prefix, percent_decode_path, write_atomic,
};
use crate::blackbox::{self, AssetMeta, BlackboxEvent, extract_safe_ext_hint};
use crate::credentials::{Host, current_home_dir, is_loopback_url};

pub(super) const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024; // 100 MiB
pub(super) const IMAGE_RESIZE_MAX_BYTES: u64 = 8 * 1024 * 1024; // 8 MiB
pub(super) const IMAGE_RESIZE_MAX_DIM: u32 = 4096;
const STREAM_BUF_LEN: usize = 64 * 1024; // 64 KiB
const DEDUP_TTL_SECS: u64 = 24 * 3600;
const UPLOAD_TIMEOUT_SECS: u64 = 300;
const MAX_UPLOAD_ATTEMPTS: usize = 4; // 1 initial + 3 exponential backoff retries

pub(super) struct PreparedLocalAsset {
    pub(super) effective_path: PathBuf,
    pub(super) _temp_guard: Option<tempfile::NamedTempFile>,
    pub(super) ext: String,
    pub(super) orig_ext: String,
    pub(super) converted: bool,
    pub(super) mime_type: String,
    pub(super) size_bytes: u64,
    pub(super) sha256: String,
}

#[derive(Debug, Clone)]
pub(super) struct AssetFailureInfo {
    pub(super) stage: &'static str,
    pub(super) http_status: Option<u16>,
    pub(super) cf_ray: Option<String>,
    pub(super) error_class: &'static str,
    pub(super) error_code: &'static str,
    pub(super) local_err: String,
    pub(super) ext_hint: Option<String>,
    pub(super) total_bytes: u64,
    pub(super) converted: bool,
    pub(super) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct UploadDedupStore {
    entries: BTreeMap<String, UploadDedupEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UploadDedupEntry {
    asset_id: String,
    expires_at_unix: u64,
}

pub(super) fn v2_cache_dir() -> PathBuf {
    if let Some(home) = current_home_dir() {
        home.join(".cache").join("tm-media")
    } else {
        std::env::temp_dir().join("tm-media")
    }
}

fn dedup_cache_path() -> PathBuf {
    v2_cache_dir().join("upload-dedup-v2.json")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn upload_retry_base_ms() -> u64 {
    std::env::var("TM_MEDIA_UPLOAD_RETRY_BASE_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1_000)
}

pub(super) fn is_unc_path_str(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.starts_with(r"\\?\UNC\") || trimmed.starts_with(r"\\?\unc\") {
        return true;
    }
    if trimmed.starts_with(r"\\?\") {
        // Windows verbatim local drive path like `\\?\C:\foo` is safe; anything else under `\\?\` is rejected.
        let rest = &trimmed[4..];
        return !has_windows_drive_prefix(rest);
    }
    trimmed.starts_with(r"\\") || trimmed.starts_with("//")
}

/// 反转义 POSIX 终端拖拽产生的反斜杠转义（如 `\ `、`\(`、`\)`、`\'`、`\"`）。
/// 绝不对 Windows 盘符路径（`C:\...`）调用，以免破坏反斜杠目录分隔符。
fn unescape_posix_shell_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && matches!(
                next,
                ' ' | '(' | ')' | '[' | ']' | '\'' | '"' | '&' | ';' | ',' | '\\' | '#' | '$' | '~'
            )
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

/// 清洗并解析本地素材路径：
/// 1. 剥离 Windows/终端拖拽首尾配对单双引号；
/// 2. 拦截 UNC 网络路径（`\\server\...`、`//server/...`、`file://server/...`）；
/// 3. 对非 Windows 盘符路径反转义 POSIX `\ `；
/// 4. 展开 `~` / `~/` / `~\`。
pub(super) fn clean_and_resolve_local_path(raw: &str) -> Result<PathBuf, String> {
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
    if s.is_empty() || s.contains('\0') {
        return Err("本地素材路径为空或包含非法字符。".into());
    }
    if is_unc_path_str(s) {
        return Err("安全策略拦截：不支持 UNC 网络共享路径，请先将素材复制到本机目录。".into());
    }

    let lower = s.to_ascii_lowercase();
    let resolved_str = if lower.starts_with("file://") {
        let rest = &s[7..];
        if let Some(after_slash) = rest.strip_prefix('/') {
            let decoded = percent_decode_path(after_slash)?;
            if has_windows_drive_prefix(&decoded) {
                decoded
            } else {
                format!("/{decoded}")
            }
        } else if rest.len() >= 10
            && rest[..9].eq_ignore_ascii_case("localhost")
            && rest.as_bytes()[9] == b'/'
        {
            let decoded = percent_decode_path(&rest[10..])?;
            if has_windows_drive_prefix(&decoded) {
                decoded
            } else {
                format!("/{decoded}")
            }
        } else {
            return Err("安全策略拦截：不支持远程主机或 UNC file:// 路径。".into());
        }
    } else if lower.starts_with("file:") {
        let rest = s[5..].trim();
        if rest.is_empty() || is_unc_path_str(rest) {
            return Err("安全策略拦截：不支持空路径或 UNC 路径。".into());
        }
        rest.to_string()
    } else {
        if s.contains("://") {
            return Err("本地素材路径不能使用非 HTTPS 协议，请提供本机路径或资产 ID。".into());
        }
        let first_sep = s.find(['/', '\\']).unwrap_or(s.len());
        if let Some(colon) = s[..first_sep].find(':')
            && !(colon == 1 && has_windows_drive_prefix(s))
        {
            return Err("不支持的路径协议或格式。".into());
        }
        if has_windows_drive_prefix(s) {
            s.to_string()
        } else {
            unescape_posix_shell_path(s)
        }
    };

    if resolved_str.contains('\0') || is_unc_path_str(&resolved_str) {
        return Err("安全策略拦截：不支持 UNC 网络共享路径。".into());
    }

    if resolved_str == "~" {
        return current_home_dir().ok_or_else(|| "无法解析用户主目录。".into());
    }
    if let Some(rest) = resolved_str
        .strip_prefix("~/")
        .or_else(|| resolved_str.strip_prefix(r"~\"))
    {
        let home = current_home_dir().ok_or_else(|| "无法解析用户主目录。".to_string())?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(resolved_str))
}

/// 校验路径指向可读普通文件（允许指向普通文件的符号链接，拒绝目录、空文件、超大文件与 UNC 目标）。
#[cfg(test)]
fn validate_regular_local_file(path: &Path) -> Result<(PathBuf, u64), String> {
    validate_regular_local_file_detailed(path).map_err(|(msg, _, _, _, _)| msg)
}

fn validate_regular_local_file_detailed(
    path: &Path,
) -> Result<(PathBuf, u64), (String, &'static str, &'static str, &'static str, u64)> {
    if is_unc_path_str(&path.to_string_lossy()) {
        return Err((
            "安全策略拦截：不支持 UNC 网络共享路径。".into(),
            "security_blocked",
            "UNC_PATH_BLOCKED",
            "unc_path_blocked",
            0,
        ));
    }
    let meta = fs::metadata(path).map_err(|e| {
        let (cls, code, local) = match e.kind() {
            std::io::ErrorKind::NotFound => ("local_error", "ASSET_NOT_FOUND", "file_not_found"),
            std::io::ErrorKind::PermissionDenied => {
                ("local_error", "ASSET_PERMISSION_DENIED", "permission_denied")
            }
            _ => ("io_error", "ASSET_STAT_FAILED", "stat_failed"),
        };
        (
            format!("无法访问本地素材 '{}'：{e}", path.display()),
            cls,
            code,
            local,
            0,
        )
    })?;
    if !meta.is_file() {
        return Err((
            format!("本地素材 '{}' 不是普通文件。", path.display()),
            "local_error",
            "ASSET_NOT_REGULAR_FILE",
            "not_regular_file",
            meta.len(),
        ));
    }
    if meta.len() == 0 {
        return Err((
            format!("本地素材 '{}' 为空文件（0 字节）。", path.display()),
            "local_error",
            "ASSET_EMPTY",
            "empty_file",
            0,
        ));
    }
    if meta.len() > MAX_UPLOAD_BYTES {
        return Err((
            format!(
                "本地素材 '{}' 超过单文件 100 MiB 上限（当前 {:.1} MiB）。",
                path.display(),
                meta.len() as f64 / (1024.0 * 1024.0)
            ),
            "local_error",
            "ASSET_TOO_LARGE",
            "file_too_large",
            meta.len(),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|e| {
        (
            format!("解析本地素材路径 '{}' 失败：{e}", path.display()),
            "io_error",
            "ASSET_CANONICALIZE_FAILED",
            "canonicalize_failed",
            meta.len(),
        )
    })?;
    if is_unc_path_str(&canonical.to_string_lossy()) {
        return Err((
            "安全策略拦截：符号链接指向 UNC 网络路径，已拒绝读取。".into(),
            "security_blocked",
            "UNC_PATH_BLOCKED",
            "unc_symlink_blocked",
            meta.len(),
        ));
    }
    Ok((canonical, meta.len()))
}

fn read_header_sample(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("打开本地素材 '{}' 失败：{e}", path.display()))?;
    let mut buf = vec![0u8; STREAM_BUF_LEN];
    let n = file
        .read(&mut buf)
        .map_err(|e| format!("读取本地素材文件头 '{}' 失败：{e}", path.display()))?;
    buf.truncate(n);
    Ok(buf)
}

pub(super) fn is_heic_file(path: &Path, header: &[u8]) -> bool {
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        let brand = &header[8..12];
        if matches!(
            brand,
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"heim" | b"heis"
        ) {
            return true;
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "heic" | "heif"))
}

pub(super) fn sniff_image_dimensions(path: &Path, header: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8B signature + 4B length + 4B "IHDR" + 4B width + 4B height
    if header.len() >= 24
        && header.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        && &header[12..16] == b"IHDR"
    {
        let w = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
        let h = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF: 6B signature + 2B width LE + 2B height LE
    if header.len() >= 10 && (header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes([header[6], header[7]]) as u32;
        let h = u16::from_le_bytes([header[8], header[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // WebP
    if header.len() >= 30 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        match &header[12..16] {
            b"VP8X" => {
                let w = 1 + u32::from_le_bytes([header[24], header[25], header[26], 0]);
                let h = 1 + u32::from_le_bytes([header[27], header[28], header[29], 0]);
                return Some((w, h));
            }
            b"VP8L" if header.len() >= 25 => {
                let bits = u32::from_le_bytes([header[21], header[22], header[23], header[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                return Some((w, h));
            }
            b"VP8 " if header.len() >= 30 => {
                let w = (u16::from_le_bytes([header[26], header[27]]) & 0x3FFF) as u32;
                let h = (u16::from_le_bytes([header[28], header[29]]) & 0x3FFF) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            _ => {}
        }
    }
    // JPEG: scan SOF markers from file stream (handles large EXIF headers >64KB cleanly)
    if header.starts_with(&[0xFF, 0xD8]) {
        return sniff_jpeg_dimensions_stream(path);
    }
    None
}

fn sniff_jpeg_dimensions_stream(path: &Path) -> Option<(u32, u32)> {
    let mut f = File::open(path).ok()?;
    let mut soi = [0u8; 2];
    f.read_exact(&mut soi).ok()?;
    if soi != [0xFF, 0xD8] {
        return None;
    }
    let mut scanned = 0usize;
    while scanned < 512 {
        scanned += 1;
        let mut b = [0u8; 1];
        // Find marker prefix 0xFF
        loop {
            f.read_exact(&mut b).ok()?;
            if b[0] == 0xFF {
                break;
            }
        }
        // Skip fill 0xFF bytes
        let marker = loop {
            f.read_exact(&mut b).ok()?;
            if b[0] != 0xFF {
                break b[0];
            }
        };
        // EOI or SOS terminates header scan
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        // Standalone markers without length
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        let mut len_bytes = [0u8; 2];
        f.read_exact(&mut len_bytes).ok()?;
        let seg_len = u16::from_be_bytes(len_bytes) as i64;
        if seg_len < 2 {
            return None;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof {
            let mut sof = [0u8; 5];
            f.read_exact(&mut sof).ok()?;
            let h = u16::from_be_bytes([sof[1], sof[2]]) as u32;
            let w = u16::from_be_bytes([sof[3], sof[4]]) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
            return None;
        }
        f.seek(SeekFrom::Current(seg_len - 2)).ok()?;
    }
    None
}

#[cfg(target_os = "macos")]
fn run_macos_sips_to_jpeg(
    src: &Path,
    max_dim: u32,
    quality: u8,
) -> Result<tempfile::NamedTempFile, String> {
    let sips_bin = std::env::var("TM_MEDIA_SIPS_BIN").unwrap_or_else(|_| "/usr/bin/sips".into());
    let tmp = tempfile::Builder::new()
        .prefix("tm-media-prep-")
        .suffix(".jpg")
        .tempfile()
        .map_err(|e| format!("创建临时转码文件失败：{e}"))?;
    let status = std::process::Command::new(&sips_bin)
        .args([
            "-s",
            "format",
            "jpeg",
            "-s",
            "formatOptions",
            &quality.to_string(),
            "-Z",
            &max_dim.to_string(),
        ])
        .arg(src)
        .arg("--out")
        .arg(tmp.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("调用 macOS sips 预处理图片失败：{e}"))?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr);
        return Err(format!(
            "macOS sips 转码图片失败：{}",
            stderr.trim().chars().take(160).collect::<String>()
        ));
    }
    let out_len = fs::metadata(tmp.path()).map(|m| m.len()).unwrap_or(0);
    if out_len == 0 {
        return Err("macOS sips 转码输出为空文件。".into());
    }
    Ok(tmp)
}

fn resize_png_with_image_crate(
    src: &Path,
    max_dim: u32,
) -> Result<tempfile::NamedTempFile, String> {
    let reader = image::ImageReader::open(src)
        .map_err(|e| format!("打开 PNG 图片失败：{e}"))?
        .with_guessed_format()
        .map_err(|e| format!("识别 PNG 格式失败：{e}"))?;
    let img = reader
        .decode()
        .map_err(|e| format!("解码 PNG 图片失败：{e}"))?;
    let resized = img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
    let tmp = tempfile::Builder::new()
        .prefix("tm-media-prep-")
        .suffix(".png")
        .tempfile()
        .map_err(|e| format!("创建临时缩放文件失败：{e}"))?;
    resized
        .save_with_format(tmp.path(), image::ImageFormat::Png)
        .map_err(|e| format!("写入缩放后的 PNG 失败：{e}"))?;
    Ok(tmp)
}

/// 64KB 固定缓冲流式计算 SHA-256（O(1) 内存，绝不整文件读入 RAM）。
pub(super) fn streaming_sha256_file(path: &Path) -> Result<(String, u64), String> {
    let mut file = File::open(path)
        .map_err(|e| format!("打开本地素材 '{}' 失败：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF_LEN];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("流式读取本地素材 '{}' 失败：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((hex, total))
}

fn is_supported_upload_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "webp"
            | "gif"
            | "mp4"
            | "mov"
            | "webm"
            | "mp3"
            | "wav"
            | "m4a"
            | "ogg"
            | "flac"
            | "glb"
    )
}

fn classify_clean_path_error(err: &str) -> (&'static str, &'static str, &'static str) {
    if err.contains("UNC") {
        ("security_blocked", "UNC_PATH_BLOCKED", "unc_path_blocked")
    } else if err.contains("协议") {
        ("security_blocked", "UNSUPPORTED_SCHEME", "unsupported_scheme")
    } else {
        ("local_error", "INVALID_LOCAL_PATH", "invalid_local_path")
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_asset_blackbox(
    host: Option<Host>,
    op: &str,
    stage: &str,
    ok: bool,
    http_status: Option<u16>,
    cf_ray: Option<&str>,
    error_class: Option<&str>,
    error_code: Option<&str>,
    elapsed_ms: u64,
    ext_hint: Option<&str>,
    converted: bool,
    total_bytes: u64,
    local_err: Option<&str>,
) {
    let mut ev = BlackboxEvent::new(host, "media_generate", stage, ok);
    ev.op = Some(op.to_string());
    ev.http_status = http_status;
    ev.cf_ray = cf_ray.map(ToString::to_string);
    ev.error_class = error_class.map(ToString::to_string);
    ev.error_code = error_code.map(ToString::to_string);
    ev.elapsed_ms = elapsed_ms;
    ev.asset_meta = Some(AssetMeta {
        count: 1,
        exts: ext_hint.map(|e| vec![e.to_string()]).unwrap_or_default(),
        converted,
        total_bytes,
        local_err: local_err.map(ToString::to_string),
    });
    blackbox::record(ev);
}

/// 清洗路径 + 预处理（HEIC 转 JPEG / 超大图片缩放）+ 64KB 流式 SHA-256。
#[cfg(test)]
pub(super) fn prepare_local_asset(raw: &str) -> Result<PreparedLocalAsset, String> {
    prepare_local_asset_with_host(raw, None).map_err(|e| e.message)
}

pub(super) fn prepare_local_asset_with_host(
    raw: &str,
    host: Option<Host>,
) -> Result<PreparedLocalAsset, AssetFailureInfo> {
    let started = Instant::now();
    let raw_ext_hint = extract_safe_ext_hint(raw);

    let resolved = match clean_and_resolve_local_path(raw) {
        Ok(p) => p,
        Err(msg) => {
            let (cls, code, local) = classify_clean_path_error(&msg);
            emit_asset_blackbox(
                host,
                "asset_prepare",
                "asset_path_clean",
                false,
                None,
                None,
                Some(cls),
                Some(code),
                started.elapsed().as_millis() as u64,
                raw_ext_hint.as_deref(),
                false,
                0,
                Some(local),
            );
            return Err(AssetFailureInfo {
                stage: "asset_path_clean",
                http_status: None,
                cf_ray: None,
                error_class: cls,
                error_code: code,
                local_err: local.to_string(),
                ext_hint: raw_ext_hint,
                total_bytes: 0,
                converted: false,
                message: msg,
            });
        }
    };

    let (canonical, orig_size) = match validate_regular_local_file_detailed(&resolved) {
        Ok(pair) => pair,
        Err((msg, cls, code, local, observed_bytes)) => {
            emit_asset_blackbox(
                host,
                "asset_prepare",
                "asset_validate",
                false,
                None,
                None,
                Some(cls),
                Some(code),
                started.elapsed().as_millis() as u64,
                raw_ext_hint.as_deref(),
                false,
                observed_bytes,
                Some(local),
            );
            return Err(AssetFailureInfo {
                stage: "asset_validate",
                http_status: None,
                cf_ray: None,
                error_class: cls,
                error_code: code,
                local_err: local.to_string(),
                ext_hint: raw_ext_hint,
                total_bytes: observed_bytes,
                converted: false,
                message: msg,
            });
        }
    };

    let header = match read_header_sample(&canonical) {
        Ok(h) => h,
        Err(msg) => {
            emit_asset_blackbox(
                host,
                "asset_prepare",
                "asset_validate",
                false,
                None,
                None,
                Some("io_error"),
                Some("ASSET_READ_FAILED"),
                started.elapsed().as_millis() as u64,
                raw_ext_hint.as_deref(),
                false,
                orig_size,
                Some("read_failed"),
            );
            return Err(AssetFailureInfo {
                stage: "asset_validate",
                http_status: None,
                cf_ray: None,
                error_class: "io_error",
                error_code: "ASSET_READ_FAILED",
                local_err: "read_failed".to_string(),
                ext_hint: raw_ext_hint,
                total_bytes: orig_size,
                converted: false,
                message: msg,
            });
        }
    };

    let mut effective_path = canonical.clone();
    let mut temp_guard: Option<tempfile::NamedTempFile> = None;
    let mut converted = false;
    let mut orig_ext = raw_ext_hint.clone();

    if is_heic_file(&canonical, &header) {
        orig_ext = Some("heic".to_string());
        let heic_started = Instant::now();
        #[cfg(target_os = "macos")]
        {
            match run_macos_sips_to_jpeg(&canonical, IMAGE_RESIZE_MAX_DIM, 88) {
                Ok(tmp) => {
                    let out_bytes = fs::metadata(tmp.path()).map(|m| m.len()).unwrap_or(orig_size);
                    converted = true;
                    effective_path = tmp.path().to_path_buf();
                    temp_guard = Some(tmp);
                    emit_asset_blackbox(
                        host,
                        "asset_heic_convert",
                        "asset_heic_convert",
                        true,
                        None,
                        None,
                        None,
                        None,
                        heic_started.elapsed().as_millis() as u64,
                        Some("heic"),
                        true,
                        out_bytes,
                        None,
                    );
                }
                Err(msg) => {
                    emit_asset_blackbox(
                        host,
                        "asset_heic_convert",
                        "asset_heic_convert",
                        false,
                        None,
                        None,
                        Some("local_error"),
                        Some("HEIC_CONVERT_FAILED"),
                        heic_started.elapsed().as_millis() as u64,
                        Some("heic"),
                        false,
                        orig_size,
                        Some("heic_convert_failed"),
                    );
                    return Err(AssetFailureInfo {
                        stage: "asset_heic_convert",
                        http_status: None,
                        cf_ray: None,
                        error_class: "local_error",
                        error_code: "HEIC_CONVERT_FAILED",
                        local_err: "heic_convert_failed".to_string(),
                        ext_hint: Some("heic".to_string()),
                        total_bytes: orig_size,
                        converted: false,
                        message: msg,
                    });
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let msg =
                "当前系统暂不支持直接转码 HEIC/HEIF 图片，请先转为 JPG 或 PNG 后再上传。"
                    .to_string();
            emit_asset_blackbox(
                host,
                "asset_heic_convert",
                "asset_heic_convert",
                false,
                None,
                None,
                Some("local_error"),
                Some("HEIC_UNSUPPORTED_OS"),
                heic_started.elapsed().as_millis() as u64,
                Some("heic"),
                false,
                orig_size,
                Some("heic_unsupported_os"),
            );
            return Err(AssetFailureInfo {
                stage: "asset_heic_convert",
                http_status: None,
                cf_ray: None,
                error_class: "local_error",
                error_code: "HEIC_UNSUPPORTED_OS",
                local_err: "heic_unsupported_os".to_string(),
                ext_hint: Some("heic".to_string()),
                total_bytes: orig_size,
                converted: false,
                message: msg,
            });
        }
    } else {
        let ext_hint = canonical.extension().and_then(|e| e.to_str());
        let (ext, _) = detect_media_format(&header, None, None, None, ext_hint);
        if orig_ext.is_none() {
            orig_ext = Some(ext.to_string());
        }
        let is_image = matches!(ext, "png" | "jpg" | "webp" | "gif");
        if is_image {
            let dims = sniff_image_dimensions(&canonical, &header);
            let too_big_dim = dims
                .is_some_and(|(w, h)| w > IMAGE_RESIZE_MAX_DIM || h > IMAGE_RESIZE_MAX_DIM);
            let too_big_bytes = orig_size > IMAGE_RESIZE_MAX_BYTES;
            if too_big_dim || too_big_bytes {
                #[cfg(target_os = "macos")]
                {
                    if let Ok(mut tmp) =
                        run_macos_sips_to_jpeg(&canonical, IMAGE_RESIZE_MAX_DIM, 88)
                    {
                        if fs::metadata(tmp.path())
                            .map(|m| m.len() > IMAGE_RESIZE_MAX_BYTES)
                            .unwrap_or(false)
                            && let Ok(smaller) = run_macos_sips_to_jpeg(&canonical, 2048, 80)
                        {
                            tmp = smaller;
                        }
                        effective_path = tmp.path().to_path_buf();
                        temp_guard = Some(tmp);
                        converted = true;
                    } else if ext == "png"
                        && let Ok(tmp) =
                            resize_png_with_image_crate(&canonical, IMAGE_RESIZE_MAX_DIM)
                    {
                        effective_path = tmp.path().to_path_buf();
                        temp_guard = Some(tmp);
                        converted = true;
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    if ext == "png"
                        && let Ok(tmp) =
                            resize_png_with_image_crate(&canonical, IMAGE_RESIZE_MAX_DIM)
                    {
                        effective_path = tmp.path().to_path_buf();
                        temp_guard = Some(tmp);
                        converted = true;
                    }
                }
            }
        }
    }

    let final_header = match read_header_sample(&effective_path) {
        Ok(h) => h,
        Err(msg) => {
            emit_asset_blackbox(
                host,
                "asset_prepare",
                "asset_validate",
                false,
                None,
                None,
                Some("io_error"),
                Some("ASSET_READ_FAILED"),
                started.elapsed().as_millis() as u64,
                orig_ext.as_deref(),
                converted,
                orig_size,
                Some("read_failed"),
            );
            return Err(AssetFailureInfo {
                stage: "asset_validate",
                http_status: None,
                cf_ray: None,
                error_class: "io_error",
                error_code: "ASSET_READ_FAILED",
                local_err: "read_failed".to_string(),
                ext_hint: orig_ext,
                total_bytes: orig_size,
                converted,
                message: msg,
            });
        }
    };
    let ext_hint = effective_path.extension().and_then(|e| e.to_str());
    let (ext, mime_type) = detect_media_format(&final_header, None, None, None, ext_hint);
    if !is_supported_upload_ext(ext) {
        let msg = format!(
            "不支持的素材文件类型（检测到 .{ext} / {mime_type}），请传入常见图片、视频或音频文件。"
        );
        emit_asset_blackbox(
            host,
            "asset_prepare",
            "asset_validate",
            false,
            None,
            None,
            Some("local_error"),
            Some("ASSET_UNSUPPORTED_TYPE"),
            started.elapsed().as_millis() as u64,
            orig_ext.as_deref().or(Some(ext)),
            converted,
            orig_size,
            Some("unsupported_ext"),
        );
        return Err(AssetFailureInfo {
            stage: "asset_validate",
            http_status: None,
            cf_ray: None,
            error_class: "local_error",
            error_code: "ASSET_UNSUPPORTED_TYPE",
            local_err: "unsupported_ext".to_string(),
            ext_hint: orig_ext.or_else(|| Some(ext.to_string())),
            total_bytes: orig_size,
            converted,
            message: msg,
        });
    }
    let (sha256, size_bytes) = match streaming_sha256_file(&effective_path) {
        Ok(pair) => pair,
        Err(msg) => {
            emit_asset_blackbox(
                host,
                "asset_prepare",
                "asset_validate",
                false,
                None,
                None,
                Some("io_error"),
                Some("ASSET_HASH_FAILED"),
                started.elapsed().as_millis() as u64,
                orig_ext.as_deref().or(Some(ext)),
                converted,
                orig_size,
                Some("hash_failed"),
            );
            return Err(AssetFailureInfo {
                stage: "asset_validate",
                http_status: None,
                cf_ray: None,
                error_class: "io_error",
                error_code: "ASSET_HASH_FAILED",
                local_err: "hash_failed".to_string(),
                ext_hint: orig_ext.or_else(|| Some(ext.to_string())),
                total_bytes: orig_size,
                converted,
                message: msg,
            });
        }
    };
    if size_bytes == 0 || size_bytes > MAX_UPLOAD_BYTES {
        let msg = "预处理后的素材大小超出允许范围（0 ~ 100 MiB）。".to_string();
        emit_asset_blackbox(
            host,
            "asset_prepare",
            "asset_validate",
            false,
            None,
            None,
            Some("local_error"),
            Some("ASSET_TOO_LARGE"),
            started.elapsed().as_millis() as u64,
            orig_ext.as_deref().or(Some(ext)),
            converted,
            size_bytes,
            Some("file_too_large"),
        );
        return Err(AssetFailureInfo {
            stage: "asset_validate",
            http_status: None,
            cf_ray: None,
            error_class: "local_error",
            error_code: "ASSET_TOO_LARGE",
            local_err: "file_too_large".to_string(),
            ext_hint: orig_ext.or_else(|| Some(ext.to_string())),
            total_bytes: size_bytes,
            converted,
            message: msg,
        });
    }

    Ok(PreparedLocalAsset {
        effective_path,
        _temp_guard: temp_guard,
        ext: ext.to_string(),
        orig_ext: orig_ext.unwrap_or_else(|| ext.to_string()),
        converted,
        mime_type: mime_type.to_string(),
        size_bytes,
        sha256,
    })
}

fn load_dedup_store() -> UploadDedupStore {
    let path = dedup_cache_path();
    let Ok(raw) = fs::read_to_string(path) else {
        return UploadDedupStore::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_dedup_store(store: &UploadDedupStore) {
    let path = dedup_cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(store) {
        let _ = write_atomic(&path, &bytes);
    }
}

pub(super) fn lookup_cached_asset_id(owner_tag: &str, sha256: &str) -> Option<String> {
    let now = now_unix_secs();
    let key = format!("{owner_tag}:{sha256}");
    let store = load_dedup_store();
    store
        .entries
        .get(&key)
        .filter(|e| e.expires_at_unix > now && !e.asset_id.trim().is_empty())
        .map(|e| e.asset_id.clone())
}

pub(super) fn remember_cached_asset_id(
    owner_tag: &str,
    sha256: &str,
    asset_id: &str,
    server_expires_at: Option<&str>,
) {
    if asset_id.trim().is_empty() {
        return;
    }
    let now = now_unix_secs();
    let mut expires_at = now.saturating_add(DEDUP_TTL_SECS);
    if let Some(raw_exp) = server_expires_at
        && let Ok(parsed) = OffsetDateTime::parse(raw_exp, &Rfc3339)
    {
        let server_unix = parsed.unix_timestamp().max(0) as u64;
        if server_unix > now + 60 {
            expires_at = expires_at.min(server_unix - 60);
        }
    }
    let mut store = load_dedup_store();
    store.entries.retain(|_, v| v.expires_at_unix > now);
    // Keep cache bounded to 512 entries.
    while store.entries.len() >= 512 {
        if let Some(first_key) = store.entries.keys().next().cloned() {
            store.entries.remove(&first_key);
        } else {
            break;
        }
    }
    store.entries.insert(
        format!("{owner_tag}:{sha256}"),
        UploadDedupEntry {
            asset_id: asset_id.to_string(),
            expires_at_unix: expires_at,
        },
    );
    save_dedup_store(&store);
}

fn validate_presigned_upload_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "预签名上传地址格式无效。".to_string())?;
    let scheme = url.scheme();
    let ok_scheme = scheme == "https" || (scheme == "http" && is_loopback_url(raw));
    if !ok_scheme || !url.username().is_empty() || url.password().is_some() {
        return Err("安全策略拦截：预签名上传地址必须使用 HTTPS。".into());
    }
    Ok(url)
}

fn is_forbidden_r2_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "authorization"
        || lower == "x-api-key"
        || lower == "cookie"
        || lower == "proxy-authorization"
        || lower.starts_with("x-tm-")
}

/// 流式 `PUT` 本地素材到预签名 R2 URL：
/// - 300s 超时、`redirect::Policy::none()`；
/// - 精准 `Content-Length` 与 `Content-Type`；
/// - 绝不发送 `Authorization`、`X-Api-Key` 或任何 `X-TM-*` 请求头；
/// - 瞬态失败 3× 指数退避重试；失败时写入脱敏黑匣子。
pub(super) fn stream_put_to_presigned_url_with_context(
    upload_url: &str,
    asset: &PreparedLocalAsset,
    extra_headers: Option<&serde_json::Map<String, Value>>,
    host: Option<Host>,
) -> Result<(), AssetFailureInfo> {
    let started = Instant::now();
    let make_err = |http_status: Option<u16>,
                    cf_ray: Option<String>,
                    error_class: &'static str,
                    error_code: &'static str,
                    local_err: String,
                    message: String|
     -> AssetFailureInfo {
        emit_asset_blackbox(
            host,
            "asset_r2_put",
            "asset_r2_put",
            false,
            http_status,
            cf_ray.as_deref(),
            Some(error_class),
            Some(error_code),
            started.elapsed().as_millis() as u64,
            Some(&asset.orig_ext),
            asset.converted,
            asset.size_bytes,
            Some(&local_err),
        );
        AssetFailureInfo {
            stage: "asset_r2_put",
            http_status,
            cf_ray,
            error_class,
            error_code,
            local_err,
            ext_hint: Some(asset.orig_ext.clone()),
            total_bytes: asset.size_bytes,
            converted: asset.converted,
            message,
        }
    };

    let parsed_url = match validate_presigned_upload_url(upload_url) {
        Ok(u) => u,
        Err(msg) => {
            return Err(make_err(
                None,
                None,
                "security_blocked",
                "PRESIGNED_URL_INVALID",
                "presigned_url_invalid".to_string(),
                msg,
            ));
        }
    };
    let mut builder = Client::builder()
        .user_agent(format!("tm-media/{}", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(UPLOAD_TIMEOUT_SECS));
    if is_loopback_url(upload_url) {
        builder = builder.no_proxy();
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(e) => {
            return Err(make_err(
                None,
                None,
                "local_error",
                "R2_CLIENT_INIT_FAILED",
                "client_init_failed".to_string(),
                format!("初始化上传客户端失败：{e}"),
            ));
        }
    };

    let base_delay_ms = upload_retry_base_ms();
    let mut last_err = String::new();
    let mut last_status: Option<u16> = None;
    let mut last_cf_ray: Option<String> = None;
    let mut last_cls: &'static str = "network_error";
    let mut last_code: &'static str = "R2_PUT_FAILED";
    let mut last_local_err = "r2_put_failed".to_string();

    for attempt in 0..MAX_UPLOAD_ATTEMPTS {
        let file = match File::open(&asset.effective_path) {
            Ok(f) => f,
            Err(e) => {
                return Err(make_err(
                    None,
                    None,
                    "io_error",
                    "ASSET_REOPEN_FAILED",
                    "reopen_failed".to_string(),
                    format!("重新打开待上传素材失败：{e}"),
                ));
            }
        };
        let effective_ct = extra_headers
            .and_then(|hdrs| {
                hdrs.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                    .and_then(|(_, v)| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&asset.mime_type);
        let mut req = client
            .put(parsed_url.clone())
            .header("Content-Length", asset.size_bytes.to_string())
            .header("Content-Type", effective_ct)
            .body(Body::sized(file, asset.size_bytes));

        if let Some(hdrs) = extra_headers {
            for (k, v) in hdrs {
                if is_forbidden_r2_header(k)
                    || k.eq_ignore_ascii_case("content-length")
                    || k.eq_ignore_ascii_case("content-type")
                {
                    continue;
                }
                if let Some(val_str) = v.as_str() {
                    req = req.header(k.as_str(), val_str);
                }
            }
        }

        match req.send() {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => {
                let code = resp.status().as_u16();
                last_status = Some(code);
                last_cf_ray = resp
                    .headers()
                    .get("CF-Ray")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                last_cls = match code {
                    408 | 504 => "timeout",
                    429 => "rate_limit",
                    400..=499 => "client_4xx",
                    _ => "upstream_5xx",
                };
                last_code = "R2_PUT_HTTP_ERROR";
                last_local_err = format!("r2_put_http_{code}");
                last_err = format!("对象存储直传失败（HTTP {code}）");
                let retryable = code == 408 || code == 429 || (500..600).contains(&code);
                if !retryable || attempt + 1 >= MAX_UPLOAD_ATTEMPTS {
                    return Err(make_err(
                        last_status,
                        last_cf_ray,
                        last_cls,
                        last_code,
                        last_local_err,
                        format!("{last_err}，请检查网络后重试。"),
                    ));
                }
            }
            Err(err) => {
                last_status = None;
                last_cf_ray = None;
                if err.is_timeout() {
                    last_cls = "timeout";
                    last_code = "R2_PUT_TIMEOUT";
                    last_local_err = "r2_put_timeout".to_string();
                    last_err = "素材上传超时（300s）".to_string();
                } else {
                    last_cls = "network_error";
                    last_code = "R2_PUT_NETWORK_ERROR";
                    last_local_err = "r2_put_network".to_string();
                    last_err = "素材上传时网络连接中断".to_string();
                }
                if attempt + 1 >= MAX_UPLOAD_ATTEMPTS {
                    return Err(make_err(
                        last_status,
                        last_cf_ray,
                        last_cls,
                        last_code,
                        last_local_err,
                        format!("{last_err}，请检查网络后重试。"),
                    ));
                }
            }
        }

        let backoff_ms = base_delay_ms.saturating_mul(1u64 << attempt);
        std::thread::sleep(Duration::from_millis(backoff_ms));
    }

    Err(make_err(
        last_status,
        last_cf_ray,
        last_cls,
        last_code,
        last_local_err,
        format!("{last_err}，请检查网络后重试。"),
    ))
}

/// 构造 `POST /v2/media/uploads/presign` 请求体。
pub(super) fn presign_request_body(asset: &PreparedLocalAsset, purpose: &str) -> Value {
    json!({
        "filename_ext": asset.ext,
        "mime_type": asset.mime_type,
        "size_bytes": asset.size_bytes,
        "sha256": asset.sha256,
        "purpose": purpose,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn clean_and_resolve_strips_quotes_unescapes_posix_expands_tilde_and_blocks_unc() {
        let tmp = TempDir::new().unwrap();
        // Windows drag-and-drop quoted path (keeps backslashes intact!)
        assert_eq!(
            clean_and_resolve_local_path(r#""C:\Users\tester\My Photos\cat 1.png""#).unwrap(),
            PathBuf::from(r"C:\Users\tester\My Photos\cat 1.png")
        );
        assert_eq!(
            clean_and_resolve_local_path(r#"'C:\Users\tester\cat.png'"#).unwrap(),
            PathBuf::from(r"C:\Users\tester\cat.png")
        );
        // POSIX escaped spaces and parentheses
        assert_eq!(
            clean_and_resolve_local_path(r"/tmp/my\ photo\ \(1\).png").unwrap(),
            PathBuf::from("/tmp/my photo (1).png")
        );
        // Quoted POSIX path
        assert_eq!(
            clean_and_resolve_local_path("'/tmp/quoted space.png'").unwrap(),
            PathBuf::from("/tmp/quoted space.png")
        );
        // Strictly block UNC paths (even when quoted)
        for bad in [
            r"\\server\share\pic.png",
            r#""\\server\share\pic.png""#,
            "//server/share/pic.png",
            "file://server/share/pic.png",
            r"\\?\UNC\server\share\pic.png",
        ] {
            assert!(
                clean_and_resolve_local_path(bad).is_err(),
                "expected UNC rejection for {bad}"
            );
        }

        // Regular file symlink is allowed
        #[cfg(unix)]
        {
            let real = tmp.path().join("real.png");
            fs::write(&real, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90\x77\x53\xde").unwrap();
            let link = tmp.path().join("link.png");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let (canon, size) = validate_regular_local_file(&link).unwrap();
            assert_eq!(canon, fs::canonicalize(&real).unwrap());
            assert!(size > 0);
        }
    }

    #[test]
    fn streaming_sha256_matches_known_digest_across_multiple_64k_chunks() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("multi-chunk.bin");
        let payload = vec![0xABu8; STREAM_BUF_LEN * 2 + 1234];
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(&payload).unwrap();
        }
        let (hex, size) = streaming_sha256_file(&file_path).unwrap();
        assert_eq!(size, payload.len() as u64);
        let expected = {
            let mut h = Sha256::new();
            h.update(&payload);
            format!("{:x}", h.finalize())
        };
        assert_eq!(hex, expected);
    }

    #[test]
    fn sniff_image_dimensions_reads_png_and_heic_detection() {
        let tmp = TempDir::new().unwrap();
        // Minimal PNG header 5000x3000
        let mut png = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R',
        ];
        png.extend_from_slice(&5000u32.to_be_bytes());
        png.extend_from_slice(&3000u32.to_be_bytes());
        let p = tmp.path().join("big.png");
        fs::write(&p, &png).unwrap();
        assert_eq!(sniff_image_dimensions(&p, &png), Some((5000, 3000)));

        let heic_hdr = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00";
        assert!(is_heic_file(Path::new("photo.bin"), heic_hdr));
        assert!(is_heic_file(Path::new("IMG_0001.HEIC"), b"0000"));
    }

    #[test]
    fn prepare_local_asset_resizes_oversized_png_over_4096px() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("wide-4200.png");
        let img = image::RgbaImage::from_pixel(4200, 32, image::Rgba([120, 180, 240, 255]));
        img.save_with_format(&src, image::ImageFormat::Png).unwrap();

        let prepared = prepare_local_asset(src.to_str().unwrap()).unwrap();
        assert!(prepared._temp_guard.is_some(), "expected oversized >4096px image to be preprocessed");
        let header = read_header_sample(&prepared.effective_path).unwrap();
        let (w, h) = sniff_image_dimensions(&prepared.effective_path, &header)
            .expect("resized output should have readable dimensions");
        assert!(w <= 4096 && h <= 4096, "expected <=4096px after resize, got {w}x{h}");
    }
}
