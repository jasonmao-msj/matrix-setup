//! 本地统一媒体工具 `tm-media` 二进制安装与四端 MCP 自动注册模块。
//!
//! 职责：
//! 1. 将随安装包内置的 `<bundle_root>/tools/tm-media(.exe)` 按 SHA-256 去重后原子安装至受管 CLI 目录
//!    （`~/.local/bin/tm-media(.exe)`），兼容 Windows 运行中占用时的 `.old` 替换。
//! 2. 幂等且非破坏性地在 Grok Build、Codex CLI、Claude Code 与 Antigravity CLI 四端配置中注册 `tm-media`
//!    stdio MCP 服务，完整保留用户既有 MCP 服务与其他配置项；遇到损坏文件时记录告警并跳过，绝不覆写。
//! 3. 支持只读检测（`needs_tm_media_update`）供启动更新提示使用，以及用户恢复原配置时精准移除 `tm-media`。

use crate::bundle::{ComponentId, sha256_file};
use crate::installer::ccswitch::resolve_ccswitch_config_dir_overrides;
use crate::installer::fs_ops::{WriteOptions, atomic_write_bytes};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use toml_edit::{Array, DocumentMut, Item, Table, value};

pub const TM_MEDIA_MCP_SERVER_NAME: &str = "tm-media";
const STARTUP_TIMEOUT_SEC: i64 = 30;
const TOOL_TIMEOUT_SEC: i64 = 300;
const CLAUDE_MCP_TOOL_TIMEOUT_KEY: &str = "MCP_TOOL_TIMEOUT";
const CLAUDE_MCP_TOOL_TIMEOUT_MS: &str = "300000";
const CLAUDE_MCP_TOOL_TIMEOUT_MIN_MS: u64 = 300_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TmMediaMcpSyncSummary {
    pub updated: Vec<ComponentId>,
    pub unchanged: Vec<ComponentId>,
    pub warnings: Vec<String>,
}

pub fn tm_media_binary_name() -> &'static str {
    if cfg!(windows) {
        "tm-media.exe"
    } else {
        "tm-media"
    }
}

pub fn bundled_tm_media_path(bundle_root: &Path) -> PathBuf {
    bundle_root.join("tools").join(tm_media_binary_name())
}

pub fn managed_tm_media_path(managed_bin_dir: &Path) -> PathBuf {
    managed_bin_dir.join(tm_media_binary_name())
}

fn has_valid_bundled_binary(src: &Path) -> bool {
    src.is_file() && fs::metadata(src).map(|m| m.len() > 0).unwrap_or(false)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn cleanup_stale_old_binaries(managed_bin_dir: &Path) {
    let prefix = format!("{}.old", tm_media_binary_name());
    let Ok(entries) = fs::read_dir(managed_bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text == prefix || text.starts_with(&format!("{prefix}.")) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn ensure_executable_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|e| format!("读取 {} 权限失败: {e}", path.display()))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
        .map_err(|e| format!("设置 {} 可执行权限失败: {e}", path.display()))
}

#[cfg(not(unix))]
fn ensure_executable_mode(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// 将内置 `tm-media` 二进制按 SHA-256 去重后原子安装至受管目录。
/// 若安装包未内置 `tm-media` 或源文件为 0 字节占位，返回 `Ok(None)`。
pub fn install_tm_media_binary(
    bundle_root: &Path,
    managed_bin_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    let src = bundled_tm_media_path(bundle_root);
    if !has_valid_bundled_binary(&src) {
        return Ok(None);
    }
    fs::create_dir_all(managed_bin_dir)
        .map_err(|e| format!("创建工具目录 {} 失败: {e}", managed_bin_dir.display()))?;
    cleanup_stale_old_binaries(managed_bin_dir);

    let dest = managed_tm_media_path(managed_bin_dir);
    let src_hash = sha256_file(&src)
        .map_err(|e| format!("计算内置 tm-media 摘要失败: {e}"))?;
    if dest.is_file() {
        if let Ok(dest_hash) = sha256_file(&dest) {
            if dest_hash.eq_ignore_ascii_case(&src_hash) {
                let _ = ensure_executable_mode(&dest);
                return Ok(Some(dest));
            }
        }
    }

    let tmp = managed_bin_dir.join(format!(
        ".{}.tmp.{}.{}",
        tm_media_binary_name(),
        std::process::id(),
        now_millis()
    ));
    let bytes =
        fs::read(&src).map_err(|e| format!("读取内置 tm-media {} 失败: {e}", src.display()))?;
    let write_res = (|| -> Result<(), String> {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| format!("创建临时文件 {} 失败: {e}", tmp.display()))?;
        f.write_all(&bytes)
            .map_err(|e| format!("写入临时文件 {} 失败: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("刷新临时文件 {} 失败: {e}", tmp.display()))?;
        drop(f);
        ensure_executable_mode(&tmp)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    replace_binary_atomically(&tmp, &dest, managed_bin_dir)?;
    cleanup_stale_old_binaries(managed_bin_dir);
    Ok(Some(dest))
}

fn replace_binary_atomically(tmp: &Path, dest: &Path, dir: &Path) -> Result<(), String> {
    if fs::rename(tmp, dest).is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        if dest.exists() {
            let backup = dir.join(format!("{}.old.{}", tm_media_binary_name(), now_millis()));
            if let Err(e) = fs::rename(dest, &backup) {
                let _ = fs::remove_file(tmp);
                return Err(format!("替换运行中 tm-media.exe 失败: {e}"));
            }
            if let Err(e) = fs::rename(tmp, dest) {
                let _ = fs::rename(&backup, dest);
                let _ = fs::remove_file(tmp);
                return Err(format!("提交新 tm-media.exe 失败: {e}"));
            }
            let _ = fs::remove_file(&backup);
            return Ok(());
        }
    }
    #[cfg(not(windows))]
    let _ = dir;

    let err = fs::rename(tmp, dest)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_else(|| "未知文件系统错误".to_owned());
    let _ = fs::remove_file(tmp);
    Err(format!("安装 tm-media 至 {} 失败: {err}", dest.display()))
}

// 只在命令参数中标注宿主。实际账号在每次调用时从对应 Live 配置读取。
fn host_args(cli: ComponentId) -> [&'static str; 3] {
    ["serve", "--host", cli.as_str()]
}

fn toml_entry_matches(
    doc: &DocumentMut,
    expected_command: &str,
    cli: ComponentId,
) -> bool {
    let Some(entry) = doc
        .get("mcp_servers")
        .and_then(|i| i.as_table_like())
        .and_then(|t| t.get(TM_MEDIA_MCP_SERVER_NAME))
        .and_then(|i| i.as_table_like())
    else {
        return false;
    };
    let cmd_ok = entry.get("command").and_then(|v| v.as_str()) == Some(expected_command);
    let args_ok = entry
        .get("args")
        .and_then(|v| v.as_array())
        .is_some_and(|a| a.iter().map(|v| v.as_str()).eq(host_args(cli).map(Some)));
    let startup_ok =
        entry.get("startup_timeout_sec").and_then(|v| v.as_integer()) == Some(STARTUP_TIMEOUT_SEC);
    let tool_ok =
        entry.get("tool_timeout_sec").and_then(|v| v.as_integer()) == Some(TOOL_TIMEOUT_SEC);
    let enabled_ok = if cli == ComponentId::Grok {
        entry.get("enabled").and_then(|v| v.as_bool()) == Some(true)
    } else {
        true
    };
    cmd_ok && args_ok && startup_ok && tool_ok && enabled_ok
}

fn upsert_toml_mcp_entry(
    path: &Path,
    cmd_str: &str,
    cli: ComponentId,
) -> Result<bool, String> {
    let raw = if path.is_file() {
        fs::read_to_string(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?
    } else {
        String::new()
    };
    let mut doc: DocumentMut = if raw.trim().is_empty() {
        DocumentMut::new()
    } else {
        raw.parse::<DocumentMut>()
            .map_err(|e| format!("解析 {} 失败（已跳过以免破坏原配置）: {e}", path.display()))?
    };

    if toml_entry_matches(&doc, cmd_str, cli) {
        return Ok(false);
    }

    if let Some(existing) = doc.get("mcp_servers") {
        if !existing.is_table_like() {
            return Err(format!(
                "{} 中 mcp_servers 不是合法表结构（已跳过以免破坏原配置）",
                path.display()
            ));
        }
    } else {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc["mcp_servers"] = Item::Table(servers);
    }

    let mut entry = Table::new();
    entry["command"] = value(cmd_str);
    let mut args = Array::new();
    for arg in host_args(cli) {
        args.push(arg);
    }
    entry["args"] = value(args);
    if cli == ComponentId::Grok {
        entry["enabled"] = value(true);
    }
    entry["startup_timeout_sec"] = value(STARTUP_TIMEOUT_SEC);
    entry["tool_timeout_sec"] = value(TOOL_TIMEOUT_SEC);

    let servers_tbl = doc["mcp_servers"]
        .as_table_like_mut()
        .ok_or_else(|| format!("{} 中 mcp_servers 不可写入", path.display()))?;
    servers_tbl.insert(TM_MEDIA_MCP_SERVER_NAME, Item::Table(entry));

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    atomic_write_bytes(
        path,
        doc.to_string().as_bytes(),
        WriteOptions::preserve_or_default(0o600),
    )
    .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    Ok(true)
}

fn read_json_object_or_empty(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.is_file() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("解析 {} 失败（已跳过以免破坏原配置）: {e}", path.display()))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(format!(
            "{} 根节点不是 JSON 对象（已跳过以免破坏原配置）",
            path.display()
        )),
    }
}

fn upsert_json_mcp_entry(
    path: &Path,
    expected_entry: Value,
    default_mode: u32,
) -> Result<bool, String> {
    let mut root = read_json_object_or_empty(path)?;
    if let Some(existing_servers) = root.get("mcpServers") {
        let Some(servers_obj) = existing_servers.as_object() else {
            return Err(format!(
                "{} 中 mcpServers 不是 JSON 对象（已跳过以免破坏原配置）",
                path.display()
            ));
        };
        if servers_obj.get(TM_MEDIA_MCP_SERVER_NAME) == Some(&expected_entry) {
            return Ok(false);
        }
    }

    let servers_val = root
        .entry("mcpServers".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers_val
        .as_object_mut()
        .ok_or_else(|| format!("{} 中 mcpServers 不可写入", path.display()))?;
    servers_obj.insert(TM_MEDIA_MCP_SERVER_NAME.to_owned(), expected_entry);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|e| format!("序列化 {} 失败: {e}", path.display()))?;
    bytes.push(b'\n');
    atomic_write_bytes(path, &bytes, WriteOptions::preserve_or_default(default_mode))
        .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    Ok(true)
}

fn claude_entry(cmd_str: &str) -> Value {
    json!({
        "type": "stdio",
        "command": cmd_str,
        "args": host_args(ComponentId::Claude),
    })
}

fn claude_mcp_timeout_value_sufficient(val: &Value) -> bool {
    match val {
        Value::String(s) => s
            .trim()
            .parse::<u64>()
            .is_ok_and(|ms| ms >= CLAUDE_MCP_TOOL_TIMEOUT_MIN_MS),
        _ => false,
    }
}

fn upsert_claude_mcp_timeout(settings_path: &Path) -> Result<bool, String> {
    let mut root = read_json_object_or_empty(settings_path)?;
    if let Some(existing_env) = root.get("env") {
        let Some(env_obj) = existing_env.as_object() else {
            return Err(format!(
                "{} 中 env 不是 JSON 对象（已跳过以免破坏原配置）",
                settings_path.display()
            ));
        };
        if env_obj
            .get(CLAUDE_MCP_TOOL_TIMEOUT_KEY)
            .is_some_and(claude_mcp_timeout_value_sufficient)
        {
            return Ok(false);
        }
    }

    let env_val = root
        .entry("env".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let env_obj = env_val
        .as_object_mut()
        .ok_or_else(|| format!("{} 中 env 不可写入", settings_path.display()))?;
    env_obj.insert(
        CLAUDE_MCP_TOOL_TIMEOUT_KEY.to_owned(),
        Value::String(CLAUDE_MCP_TOOL_TIMEOUT_MS.to_owned()),
    );

    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|e| format!("序列化 {} 失败: {e}", settings_path.display()))?;
    bytes.push(b'\n');
    atomic_write_bytes(settings_path, &bytes, WriteOptions::preserve_or_default(0o600))
        .map_err(|e| format!("写入 {} 失败: {e}", settings_path.display()))?;
    Ok(true)
}

fn claude_mcp_timeout_matches(settings_path: &Path) -> bool {
    let Ok(root) = read_json_object_or_empty(settings_path) else {
        // 文件损坏时同步逻辑会安全跳过，避免启动检测陷入反复提醒死循环
        return true;
    };
    let Some(env_val) = root.get("env") else {
        return false;
    };
    let Some(env_obj) = env_val.as_object() else {
        return true;
    };
    env_obj
        .get(CLAUDE_MCP_TOOL_TIMEOUT_KEY)
        .is_some_and(claude_mcp_timeout_value_sufficient)
}

fn agy_entry(cmd_str: &str) -> Value {
    json!({
        "command": cmd_str,
        "disabled": false,
        "args": host_args(ComponentId::Agy),
    })
}

/// 幂等同步 `tm-media` MCP 服务配置到指定的目标 CLI 列表中。
pub fn sync_tm_media_mcp_configs(
    home_dir: &Path,
    tm_media_path: &Path,
    target_clis: &[ComponentId],
) -> Result<TmMediaMcpSyncSummary, String> {
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    let cmd_str = tm_media_path.to_string_lossy().to_string();
    let mut summary = TmMediaMcpSyncSummary::default();

    for &cli in target_clis {
        if !cli.is_cli() {
            continue;
        }
        let res = match cli {
            ComponentId::Grok => {
                upsert_toml_mcp_entry(&cfg_dirs.grok_dir.join("config.toml"), &cmd_str, cli)
            }
            ComponentId::Codex => {
                upsert_toml_mcp_entry(&cfg_dirs.codex_dir.join("config.toml"), &cmd_str, cli)
            }
            ComponentId::Claude => {
                let mcp_res = upsert_json_mcp_entry(
                    &home_dir.join(".claude.json"),
                    claude_entry(&cmd_str),
                    0o600,
                );
                let timeout_res =
                    upsert_claude_mcp_timeout(&cfg_dirs.claude_dir.join("settings.json"));
                match (mcp_res, timeout_res) {
                    (Ok(a), Ok(b)) => Ok(a || b),
                    (Err(e1), Err(e2)) => {
                        summary.warnings.push(e1);
                        Err(e2)
                    }
                    (Ok(true), Err(e)) | (Err(e), Ok(true)) => {
                        summary.warnings.push(e);
                        Ok(true)
                    }
                    (Ok(false), Err(e)) | (Err(e), Ok(false)) => Err(e),
                }
            }
            ComponentId::Agy => upsert_json_mcp_entry(
                &cfg_dirs.agy_config_dir.join("mcp_config.json"),
                agy_entry(&cmd_str),
                0o644,
            ),
            _ => continue,
        };
        match res {
            Ok(true) => summary.updated.push(cli),
            Ok(false) => summary.unchanged.push(cli),
            Err(warn) => summary.warnings.push(warn),
        }
    }

    Ok(summary)
}

fn cli_mcp_config_matches(home_dir: &Path, cli: ComponentId, cmd_str: &str) -> bool {
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    match cli {
        ComponentId::Grok => {
            let Ok(raw) = fs::read_to_string(cfg_dirs.grok_dir.join("config.toml")) else {
                return false;
            };
            let Ok(doc) = raw.parse::<DocumentMut>() else {
                // 文件损坏时同步逻辑会安全跳过，避免启动检测陷入反复提醒死循环
                return true;
            };
            toml_entry_matches(&doc, cmd_str, cli)
        }
        ComponentId::Codex => {
            let Ok(raw) = fs::read_to_string(cfg_dirs.codex_dir.join("config.toml")) else {
                return false;
            };
            let Ok(doc) = raw.parse::<DocumentMut>() else {
                return true;
            };
            toml_entry_matches(&doc, cmd_str, cli)
        }
        ComponentId::Claude => {
            let path = home_dir.join(".claude.json");
            let mcp_ok = match read_json_object_or_empty(&path) {
                Ok(root) => {
                    root.get("mcpServers")
                        .and_then(Value::as_object)
                        .and_then(|s| s.get(TM_MEDIA_MCP_SERVER_NAME))
                        == Some(&claude_entry(cmd_str))
                }
                Err(_) => true,
            };
            mcp_ok && claude_mcp_timeout_matches(&cfg_dirs.claude_dir.join("settings.json"))
        }
        ComponentId::Agy => {
            let path = cfg_dirs.agy_config_dir.join("mcp_config.json");
            let Ok(root) = read_json_object_or_empty(&path) else {
                return true;
            };
            root.get("mcpServers")
                .and_then(Value::as_object)
                .and_then(|s| s.get(TM_MEDIA_MCP_SERVER_NAME))
                == Some(&agy_entry(cmd_str))
        }
        _ => true,
    }
}

/// 纯只读检测 `tm-media` 的同步需求类型：
/// - 未内置有效二进制或本地与全部目标 CLI 均已同步 -> `None`
/// - 本地二进制已存在但哈希落后于内置版本 -> `Upgrade`
/// - 本地二进制缺失，或仅目标 CLI 尚未完成 MCP 注册 -> `Install`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmMediaPendingKind {
    None,
    Install,
    Upgrade,
}

pub fn inspect_tm_media_pending_kind(
    bundle_root: &Path,
    managed_bin_dir: &Path,
    home_dir: &Path,
    target_clis: &[ComponentId],
) -> TmMediaPendingKind {
    let src = bundled_tm_media_path(bundle_root);
    if !has_valid_bundled_binary(&src) {
        return TmMediaPendingKind::None;
    }
    let dest = managed_tm_media_path(managed_bin_dir);
    if !dest.is_file() {
        return TmMediaPendingKind::Install;
    }
    let binary_current = if let (Ok(src_hash), Ok(dest_hash)) =
        (sha256_file(&src), sha256_file(&dest))
    {
        src_hash.eq_ignore_ascii_case(&dest_hash)
    } else {
        false
    };
    if !binary_current {
        return TmMediaPendingKind::Upgrade;
    }
    let cmd_str = dest.to_string_lossy().to_string();
    let missing_mcp = target_clis
        .iter()
        .copied()
        .filter(|c| c.is_cli())
        .any(|cli| !cli_mcp_config_matches(home_dir, cli, &cmd_str));
    if missing_mcp {
        TmMediaPendingKind::Install
    } else {
        TmMediaPendingKind::None
    }
}

/// 纯只读检测：安装包内置有效 `tm-media` 且本地二进制缺失/版本不同步，或任一目标 CLI 尚未注册时返回 `true`。
pub fn needs_tm_media_update(
    bundle_root: &Path,
    managed_bin_dir: &Path,
    home_dir: &Path,
    target_clis: &[ComponentId],
) -> bool {
    inspect_tm_media_pending_kind(bundle_root, managed_bin_dir, home_dir, target_clis)
        != TmMediaPendingKind::None
}

fn remove_toml_mcp_entry(path: &Path) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(false);
    }
    let Ok(mut doc) = raw.parse::<DocumentMut>() else {
        return Ok(false);
    };
    let mut removed = false;
    let mut remove_root = false;
    if let Some(servers) = doc.get_mut("mcp_servers").and_then(|i| i.as_table_like_mut()) {
        if servers.remove(TM_MEDIA_MCP_SERVER_NAME).is_some() {
            removed = true;
        }
        remove_root = servers.is_empty();
    }
    if !removed {
        return Ok(false);
    }
    if remove_root {
        doc.remove("mcp_servers");
    }
    atomic_write_bytes(
        path,
        doc.to_string().as_bytes(),
        WriteOptions::preserve_or_default(0o600),
    )
    .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    Ok(true)
}

fn remove_json_mcp_entry(path: &Path, default_mode: u32) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let Ok(mut root) = read_json_object_or_empty(path) else {
        return Ok(false);
    };
    let mut removed = false;
    if let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) {
        if servers.remove(TM_MEDIA_MCP_SERVER_NAME).is_some() {
            removed = true;
        }
    }
    if !removed {
        return Ok(false);
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|e| format!("序列化 {} 失败: {e}", path.display()))?;
    bytes.push(b'\n');
    atomic_write_bytes(path, &bytes, WriteOptions::preserve_or_default(default_mode))
        .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    Ok(true)
}

/// 从指定 CLI 配置中精准移除 `tm-media` MCP 条目，100% 保留用户其他 MCP 服务与设置。
pub fn remove_tm_media_mcp_configs(home_dir: &Path, target_clis: &[ComponentId]) {
    let cfg_dirs = resolve_ccswitch_config_dir_overrides(home_dir);
    for &cli in target_clis {
        match cli {
            ComponentId::Grok => {
                let _ = remove_toml_mcp_entry(&cfg_dirs.grok_dir.join("config.toml"));
            }
            ComponentId::Codex => {
                let _ = remove_toml_mcp_entry(&cfg_dirs.codex_dir.join("config.toml"));
            }
            ComponentId::Claude => {
                let _ = remove_json_mcp_entry(&home_dir.join(".claude.json"), 0o600);
            }
            ComponentId::Agy => {
                let _ = remove_json_mcp_entry(&cfg_dirs.agy_config_dir.join("mcp_config.json"), 0o644);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_fake_bundle_binary(bundle_root: &Path, content: &[u8]) -> PathBuf {
        let p = bundled_tm_media_path(bundle_root);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn installs_dedups_and_updates_tm_media_binary() {
        let bundle = TempDir::new().unwrap();
        let bin_dir = TempDir::new().unwrap();

        // 未内置时优雅跳过
        assert_eq!(
            install_tm_media_binary(bundle.path(), bin_dir.path()).unwrap(),
            None
        );

        // 0 字节占位也跳过
        write_fake_bundle_binary(bundle.path(), b"");
        assert_eq!(
            install_tm_media_binary(bundle.path(), bin_dir.path()).unwrap(),
            None
        );

        // 有效二进制安装并设置权限
        write_fake_bundle_binary(bundle.path(), b"fake-tm-media-v1");
        let installed = install_tm_media_binary(bundle.path(), bin_dir.path())
            .unwrap()
            .expect("should install");
        assert_eq!(installed, managed_tm_media_path(bin_dir.path()));
        assert_eq!(fs::read(&installed).unwrap(), b"fake-tm-media-v1");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&installed).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        // SHA-256 相同时跳过重写
        let installed_again = install_tm_media_binary(bundle.path(), bin_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(installed_again, installed);

        // 升级新版二进制可原子覆盖
        write_fake_bundle_binary(bundle.path(), b"fake-tm-media-v2-newer");
        install_tm_media_binary(bundle.path(), bin_dir.path()).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), b"fake-tm-media-v2-newer");
    }

    #[test]
    fn upgrades_previous_unbound_mcp_registrations_once() {
        let home = TempDir::new().unwrap();
        let path = home.path().join(tm_media_binary_name());
        let cmd = path.to_str().unwrap();
        for name in [".codex", ".grok"] {
            let dir = home.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            let mut doc = DocumentMut::new();
            let mut server = Table::new();
            server["command"] = value(cmd);
            server["args"] = value(Array::new());
            server["enabled"] = value(true);
            server["startup_timeout_sec"] = value(STARTUP_TIMEOUT_SEC);
            server["tool_timeout_sec"] = value(TOOL_TIMEOUT_SEC);
            doc["mcp_servers"]["tm-media"] = Item::Table(server);
            fs::write(dir.join("config.toml"), doc.to_string()).unwrap();
        }
        fs::create_dir_all(home.path().join(".gemini/config")).unwrap();
        for name in [".claude.json", ".gemini/config/mcp_config.json"] {
            let mut entry = if name == ".claude.json" { claude_entry(cmd) } else { agy_entry(cmd) };
            entry["args"] = json!([]);
            let doc = json!({"mcpServers":{"tm-media":entry}});
            fs::write(home.path().join(name), doc.to_string()).unwrap();
        }
        for cli in ComponentId::CLIS {
            assert!(!cli_mcp_config_matches(home.path(), cli, cmd));
        }
        let sync = || sync_tm_media_mcp_configs(home.path(), &path, &ComponentId::CLIS).unwrap();
        assert_eq!(sync().updated.len(), 4);
        for cli in ComponentId::CLIS {
            assert!(cli_mcp_config_matches(home.path(), cli, cmd));
        }
        assert_eq!(sync().unchanged.len(), 4);
    }

    #[test]
    fn syncs_preserves_and_removes_mcp_configs_across_all_four_clis() {
        let bundle = TempDir::new().unwrap();
        let bin_dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();

        write_fake_bundle_binary(bundle.path(), b"tm-media-bin-v1");
        assert!(needs_tm_media_update(
            bundle.path(),
            bin_dir.path(),
            home.path(),
            &ComponentId::CLIS
        ));
        let tm_path = install_tm_media_binary(bundle.path(), bin_dir.path())
            .unwrap()
            .unwrap();
        let cmd_str = tm_path.to_string_lossy().to_string();

        // 预置用户自定义配置与 MCP 服务，以及空 agy mcp_config.json
        let custom_grok = home.path().join("custom-grok");
        fs::create_dir_all(home.path().join(".cc-switch")).unwrap();
        fs::write(
            home.path().join(".cc-switch/settings.json"),
            r#"{"grokConfigDir":"~/custom-grok"}"#,
        )
        .unwrap();
        fs::create_dir_all(&custom_grok).unwrap();
        fs::write(
            custom_grok.join("config.toml"),
            "[ui]\ntheme = \"dark\"\n\n[mcp_servers.user_grok_mcp]\ncommand = \"my-grok-mcp\"\n",
        )
        .unwrap();

        let codex_dir = home.path().join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"OpenAI\"\n\n[mcp_servers.user_codex_mcp]\ncommand = \"my-codex-mcp\"\n",
        )
        .unwrap();

        fs::write(
            home.path().join(".claude.json"),
            r#"{"userID":"u-demo","projects":{"/demo":{}},"mcpServers":{"user_claude_mcp":{"type":"stdio","command":"my-claude-mcp","args":[]}}}"#,
        )
        .unwrap();

        let agy_dir = home.path().join(".gemini/config");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::write(agy_dir.join("mcp_config.json"), "").unwrap();

        // 首次同步：4 端全部更新
        let s1 = sync_tm_media_mcp_configs(home.path(), &tm_path, &ComponentId::CLIS).unwrap();
        assert_eq!(s1.updated.len(), 4);
        assert!(s1.warnings.is_empty());

        // 校验 Grok TOML
        let grok_doc: DocumentMut = fs::read_to_string(custom_grok.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(grok_doc["ui"]["theme"].as_str(), Some("dark"));
        assert_eq!(grok_doc["mcp_servers"]["user_grok_mcp"]["command"].as_str(), Some("my-grok-mcp"));
        assert_eq!(grok_doc["mcp_servers"]["tm-media"]["command"].as_str(), Some(cmd_str.as_str()));
        assert_eq!(grok_doc["mcp_servers"]["tm-media"]["enabled"].as_bool(), Some(true));
        assert_eq!(grok_doc["mcp_servers"]["tm-media"]["startup_timeout_sec"].as_integer(), Some(30));
        assert_eq!(grok_doc["mcp_servers"]["tm-media"]["tool_timeout_sec"].as_integer(), Some(300));

        // 校验 Codex TOML
        let codex_doc: DocumentMut = fs::read_to_string(codex_dir.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(codex_doc["model_provider"].as_str(), Some("OpenAI"));
        assert_eq!(codex_doc["mcp_servers"]["user_codex_mcp"]["command"].as_str(), Some("my-codex-mcp"));
        assert_eq!(codex_doc["mcp_servers"]["tm-media"]["command"].as_str(), Some(cmd_str.as_str()));
        assert!(codex_doc["mcp_servers"]["tm-media"].get("enabled").is_none());

        // 校验 Claude JSON
        let claude_json: Value =
            serde_json::from_str(&fs::read_to_string(home.path().join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(claude_json["userID"], "u-demo");
        assert!(claude_json["projects"].is_object());
        assert_eq!(claude_json["mcpServers"]["user_claude_mcp"]["command"], "my-claude-mcp");
        assert_eq!(claude_json["mcpServers"]["tm-media"]["type"], "stdio");
        assert_eq!(claude_json["mcpServers"]["tm-media"]["command"], cmd_str);
        assert_eq!(claude_json["mcpServers"]["tm-media"]["args"], json!(["serve", "--host", "claude"]));

        // 校验 Agy JSON（空文件正常视作 {}）
        let agy_json: Value =
            serde_json::from_str(&fs::read_to_string(agy_dir.join("mcp_config.json")).unwrap())
                .unwrap();
        assert_eq!(agy_json["mcpServers"]["tm-media"]["command"], cmd_str);
        assert_eq!(agy_json["mcpServers"]["tm-media"]["disabled"], false);
        assert_eq!(agy_json["mcpServers"]["tm-media"]["args"], json!(["serve", "--host", "agy"]));
        for (doc, host) in [(&grok_doc, "grok"), (&codex_doc, "codex")] {
            let entry = &doc["mcp_servers"]["tm-media"];
            let args = entry["args"].as_array().unwrap();
            assert!(args.iter().map(|v| v.as_str().unwrap()).eq(["serve", "--host", host]));
            assert!(entry.get("env").is_none());
        }

        // 幂等检测：此时应无需更新且二次同步全部 unchanged
        assert!(!needs_tm_media_update(
            bundle.path(),
            bin_dir.path(),
            home.path(),
            &ComponentId::CLIS
        ));
        let s2 = sync_tm_media_mcp_configs(home.path(), &tm_path, &ComponentId::CLIS).unwrap();
        assert!(s2.updated.is_empty());
        assert_eq!(s2.unchanged.len(), 4);

        // 精准移除：用户既有 MCP 100% 完好保留，tm-media 被清理
        remove_tm_media_mcp_configs(home.path(), &ComponentId::CLIS);
        let grok_after: DocumentMut = fs::read_to_string(custom_grok.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(grok_after["mcp_servers"].get("tm-media").is_none());
        assert_eq!(grok_after["mcp_servers"]["user_grok_mcp"]["command"].as_str(), Some("my-grok-mcp"));

        let codex_after: DocumentMut = fs::read_to_string(codex_dir.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(codex_after["mcp_servers"].get("tm-media").is_none());
        assert_eq!(codex_after["mcp_servers"]["user_codex_mcp"]["command"].as_str(), Some("my-codex-mcp"));

        let claude_after: Value =
            serde_json::from_str(&fs::read_to_string(home.path().join(".claude.json")).unwrap())
                .unwrap();
        assert!(claude_after["mcpServers"].get("tm-media").is_none());
        assert_eq!(claude_after["mcpServers"]["user_claude_mcp"]["command"], "my-claude-mcp");

        let agy_after: Value =
            serde_json::from_str(&fs::read_to_string(agy_dir.join("mcp_config.json")).unwrap())
                .unwrap();
        assert!(agy_after["mcpServers"].get("tm-media").is_none());
    }

    #[test]
    fn skips_invalid_json_without_clobbering_claude_json() {
        let home = TempDir::new().unwrap();
        let claude_path = home.path().join(".claude.json");
        fs::write(&claude_path, "{broken json").unwrap();
        let res = sync_tm_media_mcp_configs(
            home.path(),
            Path::new("/usr/local/bin/tm-media"),
            &[ComponentId::Claude],
        )
        .unwrap();
        assert_eq!(res.warnings.len(), 1);
        assert_eq!(fs::read_to_string(&claude_path).unwrap(), "{broken json");
    }

    #[test]
    fn inspects_tm_media_pending_kind_install_vs_upgrade_vs_none() {
        let bundle = TempDir::new().unwrap();
        let bin_dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();

        // 无内置二进制 -> None
        assert_eq!(
            inspect_tm_media_pending_kind(bundle.path(), bin_dir.path(), home.path(), &[ComponentId::Codex]),
            TmMediaPendingKind::None
        );

        // 内置存在但本地未装 -> Install
        write_fake_bundle_binary(bundle.path(), b"tm-media-v1");
        assert_eq!(
            inspect_tm_media_pending_kind(bundle.path(), bin_dir.path(), home.path(), &[ComponentId::Codex]),
            TmMediaPendingKind::Install
        );

        // 二进制已装但 MCP 未注册 -> Install
        let tm_path = install_tm_media_binary(bundle.path(), bin_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(
            inspect_tm_media_pending_kind(bundle.path(), bin_dir.path(), home.path(), &[ComponentId::Codex]),
            TmMediaPendingKind::Install
        );

        // MCP 注册完成 -> None
        sync_tm_media_mcp_configs(home.path(), &tm_path, &[ComponentId::Codex]).unwrap();
        assert_eq!(
            inspect_tm_media_pending_kind(bundle.path(), bin_dir.path(), home.path(), &[ComponentId::Codex]),
            TmMediaPendingKind::None
        );

        // 内置替换为新版二进制且本地已有旧版 -> Upgrade
        write_fake_bundle_binary(bundle.path(), b"tm-media-v2-upgraded");
        assert_eq!(
            inspect_tm_media_pending_kind(bundle.path(), bin_dir.path(), home.path(), &[ComponentId::Codex]),
            TmMediaPendingKind::Upgrade
        );
    }

    #[test]
    fn merges_claude_mcp_tool_timeout_preserving_existing_env_and_custom_dir() {
        let home = TempDir::new().unwrap();
        let tm_path = home.path().join(tm_media_binary_name());
        let claude_dir = home.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings_path = claude_dir.join("settings.json");
        fs::write(
            &settings_path,
            r#"{
  "theme": "dark",
  "permissions": { "allow": ["Read"] },
  "env": {
    "ANTHROPIC_BASE_URL": "https://token-matrix.com",
    "DISABLE_TELEMETRY": "1",
    "USER_CUSTOM_VAR": "keep-me"
  }
}"#,
        )
        .unwrap();

        let s1 = sync_tm_media_mcp_configs(home.path(), &tm_path, &[ComponentId::Claude]).unwrap();
        assert_eq!(s1.updated, vec![ComponentId::Claude]);
        assert!(s1.warnings.is_empty());

        let after: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(after["theme"], "dark");
        assert_eq!(after["permissions"]["allow"], json!(["Read"]));
        assert_eq!(after["env"]["ANTHROPIC_BASE_URL"], "https://token-matrix.com");
        assert_eq!(after["env"]["DISABLE_TELEMETRY"], "1");
        assert_eq!(after["env"]["USER_CUSTOM_VAR"], "keep-me");
        assert_eq!(after["env"]["MCP_TOOL_TIMEOUT"], "300000");

        // 幂等二次同步不再重复写入
        let s2 = sync_tm_media_mcp_configs(home.path(), &tm_path, &[ComponentId::Claude]).unwrap();
        assert!(s2.updated.is_empty());
        assert_eq!(s2.unchanged, vec![ComponentId::Claude]);

        // 用户已配更高超时（如 600000）不被降级
        fs::write(
            &settings_path,
            r#"{"env":{"MCP_TOOL_TIMEOUT":"600000","KEEP":"yes"}}"#,
        )
        .unwrap();
        assert!(cli_mcp_config_matches(
            home.path(),
            ComponentId::Claude,
            &tm_path.to_string_lossy()
        ));
        let s3 = sync_tm_media_mcp_configs(home.path(), &tm_path, &[ComponentId::Claude]).unwrap();
        assert!(s3.updated.is_empty());
        let preserved: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(preserved["env"]["MCP_TOOL_TIMEOUT"], "600000");
        assert_eq!(preserved["env"]["KEEP"], "yes");

        // 过低超时（如 60000）会被自动升级为 300000
        fs::write(
            &settings_path,
            r#"{"env":{"MCP_TOOL_TIMEOUT":"60000","KEEP":"yes"}}"#,
        )
        .unwrap();
        assert!(!cli_mcp_config_matches(
            home.path(),
            ComponentId::Claude,
            &tm_path.to_string_lossy()
        ));
        let s4 = sync_tm_media_mcp_configs(home.path(), &tm_path, &[ComponentId::Claude]).unwrap();
        assert_eq!(s4.updated, vec![ComponentId::Claude]);
        let upgraded: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(upgraded["env"]["MCP_TOOL_TIMEOUT"], "300000");
        assert_eq!(upgraded["env"]["KEEP"], "yes");

        // 损坏的 settings.json 安全跳过不覆写
        fs::write(&settings_path, "{invalid json").unwrap();
        let s5 = sync_tm_media_mcp_configs(home.path(), &tm_path, &[ComponentId::Claude]).unwrap();
        assert_eq!(s5.warnings.len(), 1);
        assert_eq!(fs::read_to_string(&settings_path).unwrap(), "{invalid json");
    }
}
