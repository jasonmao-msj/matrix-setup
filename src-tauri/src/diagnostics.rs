use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 前端实时状态面板展示的最近事件条数
const UI_EVENT_LIMIT: usize = 200;
/// 符合 `server/feedback-api.md` 的单进程最大上报日志行数
pub const REPORT_MAX_LINES: usize = 1024;
/// 符合 `server/feedback-api.md` 的 `logs` 字段 JSON 转义后最大字节预算（192 KiB，为 256 KiB 总包体预留充足元数据空间）
pub const REPORT_MAX_ENCODED_BYTES: usize = 192 * 1024;
/// 本地 `logs/setup.log` 单文件上限（2 MiB，超出后滚动为 `setup.previous.log`）
const LOCAL_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

const HIDDEN: &str = "[已隐藏]";

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentModelRecord {
    pub family: Option<String>,
    pub doctor_model: Option<String>,
    pub client_model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorTaskRecord {
    pub component: String,
    pub stage: String,
    pub deterministic_error: String,
    pub doctor_triggered: bool,
    #[serde(default)]
    pub doctor_engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_verify_passed: Option<bool>,
    pub doctor_model: Option<String>,
    pub outcome: String,
    #[serde(default)]
    pub rounds: u32,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub summary: String,
}

#[derive(Clone)]
pub struct Diagnostics {
    file: Option<PathBuf>,
    inner: Arc<Mutex<DiagnosticsInner>>,
}

#[derive(Default)]
struct DiagnosticsInner {
    ui_events: VecDeque<String>,
    recent_lines: VecDeque<String>,
    models: BTreeMap<String, ComponentModelRecord>,
    default_doctor_model: Option<String>,
    last_task: Option<DoctorTaskRecord>,
    run_tasks: Vec<DoctorTaskRecord>,
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl Diagnostics {
    /// 纯内存诊断实例（用于单元测试或未挂载应用数据目录的场景）。
    pub fn in_memory() -> Self {
        Self {
            file: None,
            inner: Arc::new(Mutex::new(DiagnosticsInner::default())),
        }
    }

    /// 绑定应用数据目录，将脱敏后的结构化诊断日志实时落盘至 `<app_data>/logs/setup.log`。
    pub fn with_app_data(app_data_dir: &Path) -> Self {
        let file = app_data_dir.join("logs").join("setup.log");
        let instance = Self {
            file: Some(file),
            inner: Arc::new(Mutex::new(DiagnosticsInner::default())),
        };
        instance.write_stage(
            "INFO",
            "startup",
            format!(
                "Token Matrix Setup v{} 启动 ({}-{})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            None,
        );
        instance
    }

    pub fn log_file_path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// 兼容现有调用点：记录一条 `INFO [setup]` 脱敏事件并同步写入本地日志文件。
    pub fn record(&self, message: impl AsRef<str>, active_secret: Option<&str>) {
        self.write_stage("INFO", "setup", message, active_secret);
    }

    /// 按级别与阶段写入脱敏日志：同时更新前端事件队列、当前进程 1024 行上报缓冲与本地 `logs/setup.log`。
    pub fn write_stage(
        &self,
        level: &str,
        stage: &str,
        message: impl AsRef<str>,
        active_secret: Option<&str>,
    ) {
        let redacted_msg = Self::redact(message.as_ref(), active_secret)
            .replace('\r', " ")
            .replace('\n', " ⏎ ");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs();
        let millis = now.subsec_millis();

        let ui_entry = format!("[{secs}] {redacted_msg}");
        let log_line = format!("{secs}.{millis:03} {level} [{stage}] {redacted_msg}\n");

        if cfg!(all(debug_assertions, not(test))) {
            let _ = io::stderr().write_all(log_line.as_bytes());
        }

        let Ok(mut guard) = self.inner.lock() else {
            return;
        };

        if let Some(path) = &self.file {
            let _ = append_with_rotation(path, log_line.as_bytes(), LOCAL_LOG_MAX_BYTES);
        }

        if guard.ui_events.len() >= UI_EVENT_LIMIT {
            guard.ui_events.pop_front();
        }
        guard.ui_events.push_back(ui_entry);

        if guard.recent_lines.len() >= REPORT_MAX_LINES {
            guard.recent_lines.pop_front();
        }
        guard.recent_lines.push_back(log_line);
    }

    /// 记录各组件的模型选择（对可能含敏感词的自定义模型名同样执行脱敏），供 `/v1/feedback` 上报。
    pub fn record_component_models(
        &self,
        component: &str,
        family: Option<&str>,
        doctor_model: Option<&str>,
        client_model: Option<&str>,
        active_secret: Option<&str>,
    ) {
        let clean = |v: &str| Self::redact(v, active_secret);
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some(dm) = doctor_model {
            guard.default_doctor_model = Some(clean(dm));
        }
        guard.models.insert(
            component.to_owned(),
            ComponentModelRecord {
                family: family.map(str::to_owned),
                doctor_model: doctor_model.map(clean),
                client_model: client_model.map(clean),
            },
        );
    }

    pub fn clear_models_and_tasks(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.models.clear();
            guard.default_doctor_model = None;
            guard.last_task = None;
            guard.run_tasks.clear();
        }
    }

    pub fn clear_last_task(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.last_task = None;
        }
    }

    pub fn clear_run_tasks(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.last_task = None;
            guard.run_tasks.clear();
        }
    }

    pub fn run_tasks_snapshot(&self) -> Vec<DoctorTaskRecord> {
        self.inner
            .lock()
            .map(|g| g.run_tasks.clone())
            .unwrap_or_default()
    }

    /// 记录 5% Codex CLI Doctor 触发或确定性阶段失败的结构化排障摘要，并落盘到 `logs/setup.log`。
    pub fn record_task_summary(&self, mut task: DoctorTaskRecord, active_secret: Option<&str>) {
        task.deterministic_error = Self::redact(&task.deterministic_error, active_secret);
        task.summary = Self::redact(&task.summary, active_secret);
        task.doctor_model = task
            .doctor_model
            .as_deref()
            .map(|m| Self::redact(m, active_secret));

        let level = if task.outcome == "healed" {
            "INFO"
        } else {
            "ERROR"
        };
        let stage_tag = if task.doctor_triggered {
            "doctor.codex"
        } else {
            "installer.fault"
        };
        let line = format!(
            "component={} stage={} doctor={} model={} outcome={} exit={:?} elapsedMs={} err={} summary={}",
            task.component,
            task.stage,
            task.doctor_triggered,
            task.doctor_model.as_deref().unwrap_or("none"),
            task.outcome,
            task.exit_code,
            task.elapsed_ms,
            Self::excerpt(&task.deterministic_error, active_secret, 360),
            Self::excerpt(&task.summary, active_secret, 1200),
        );
        self.write_stage(level, stage_tag, line, active_secret);

        if let Ok(mut guard) = self.inner.lock() {
            guard.run_tasks.push(task.clone());
            guard.last_task = Some(task);
        }
    }

    pub fn last_task(&self) -> Option<DoctorTaskRecord> {
        self.inner.lock().ok().and_then(|g| g.last_task.clone())
    }

    pub fn resolve_feedback_context(
        &self,
        requested_platform: Option<&str>,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<DoctorTaskRecord>,
    ) {
        let Ok(guard) = self.inner.lock() else {
            return (None, None, None, None, None);
        };
        let last_task = guard.last_task.clone();
        let platform = requested_platform
            .map(str::to_owned)
            .or_else(|| last_task.as_ref().map(|t| t.component.clone()));

        let model_rec = platform
            .as_deref()
            .and_then(|p| guard.models.get(p))
            .cloned();

        let family = model_rec.as_ref().and_then(|r| r.family.clone());
        let doctor_model = last_task
            .as_ref()
            .and_then(|t| t.doctor_model.clone())
            .or_else(|| model_rec.as_ref().and_then(|r| r.doctor_model.clone()))
            .or_else(|| guard.default_doctor_model.clone());
        let client_model = model_rec.and_then(|r| r.client_model);

        (platform, family, doctor_model, client_model, last_task)
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|g| g.ui_events.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 导出符合 `server/feedback-api.md` 契约的当前进程脱敏日志：
    /// 最多 1024 行，且按 JSON 字符串转义后的字节长度不超过 192 KiB（保留最新完整行）。
    pub fn report_logs(&self, active_secret: Option<&str>) -> String {
        let Ok(guard) = self.inner.lock() else {
            return String::new();
        };
        let mut selected = Vec::new();
        let mut remaining = REPORT_MAX_ENCODED_BYTES;
        for line in guard.recent_lines.iter().rev().take(REPORT_MAX_LINES) {
            let safe = Self::redact(line, active_secret);
            let encoded_len = serde_json::to_vec(&safe)
                .map(|v| v.len().saturating_sub(2))
                .unwrap_or(safe.len() * 2);
            if encoded_len > remaining {
                break;
            }
            remaining -= encoded_len;
            selected.push(safe);
        }
        selected.reverse();
        selected.concat()
    }

    /// 统一脱敏规则：隐藏当前 API Key、`Bearer <token>`、常见密钥前缀（`sk-`/`ghp_`/`AIza` 等）及用户主目录路径。
    pub fn redact(input: &str, active_secret: Option<&str>) -> String {
        let mut out = input.to_string();
        if let Some(secret) = active_secret.map(str::trim).filter(|s| s.len() >= 5) {
            out = out.replace(secret, HIDDEN);
        }

        for var in ["USERPROFILE", "HOME"] {
            let Some(home_os) = std::env::var_os(var) else {
                continue;
            };
            let home_cow = home_os.to_string_lossy();
            let home = home_cow.trim_end_matches(['/', '\\']);
            if home.len() > 3 {
                let escaped_win = home.replace('\\', "\\\\");
                if escaped_win != home {
                    out = out.replace(&escaped_win, "~");
                }
                out = out.replace(home, "~");
            }
        }

        let is_token_char =
            |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        let mut scanned = String::with_capacity(out.len());
        let mut rest = out.as_str();
        'outer: while !rest.is_empty() {
            let at_boundary = scanned.chars().next_back().is_none_or(|c| !is_token_char(c));
            if at_boundary {
                // 检查大小写不敏感的 `Bearer <token>`（先按字节比较避免多字节 UTF-8 边界切片 panic）
                if rest.len() > 7 && rest.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
                    let body = &rest[7..];
                    let body_trimmed = body.trim_start_matches(' ');
                    let len = body_trimmed
                        .find(|c: char| !is_token_char(c))
                        .unwrap_or(body_trimmed.len());
                    if len >= 8 {
                        scanned.push_str(&rest[..7]);
                        scanned.push_str(HIDDEN);
                        rest = &body_trimmed[len..];
                        continue 'outer;
                    }
                }
                // 脱敏 TOML / JSON 中任意 experimental_bearer_token 凭据值（不依赖前缀或当前 active_secret）
                const BEARER_KEY: &str = "experimental_bearer_token";
                if rest.len() > BEARER_KEY.len()
                    && rest.as_bytes()[..BEARER_KEY.len()].eq_ignore_ascii_case(BEARER_KEY.as_bytes())
                {
                    let after_key = &rest[BEARER_KEY.len()..];
                    let mut idx = 0usize;
                    let bytes = after_key.as_bytes();
                    while idx < bytes.len() && matches!(bytes[idx], b'"' | b'\'' | b' ' | b'\t') {
                        idx += 1;
                    }
                    if idx < bytes.len() && matches!(bytes[idx], b'=' | b':') {
                        idx += 1;
                        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
                            idx += 1;
                        }
                        if idx < bytes.len() && matches!(bytes[idx], b'"' | b'\'') {
                            let quote = bytes[idx];
                            let val_start = idx + 1;
                            if let Some(rel_end) = after_key[val_start..].find(quote as char) {
                                scanned.push_str(&rest[..BEARER_KEY.len() + val_start]);
                                scanned.push_str(HIDDEN);
                                scanned.push(quote as char);
                                rest = &after_key[val_start + rel_end + 1..];
                                continue 'outer;
                            }
                        }
                    }
                }
                for prefix in ["sk-", "tmo_", "tm_oa_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "AIza"] {
                    if let Some(body) = rest.strip_prefix(prefix) {
                        let len = body
                            .find(|c: char| !is_token_char(c))
                            .unwrap_or(body.len());
                        if len >= 8 {
                            scanned.push_str(HIDDEN);
                            rest = &body[len..];
                            continue 'outer;
                        }
                    }
                }
            }
            let ch = rest.chars().next().unwrap();
            scanned.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
        scanned
    }

    /// 脱敏后按 UTF-8 字符边界截取开头 1/4 与末尾 3/4，并序列化为单行 JSON 字符串，确保尾部关键报错不丢失。
    pub fn excerpt(text: &str, active_secret: Option<&str>, limit: usize) -> String {
        let clean = Self::redact(text, active_secret);
        let limit = limit.max(32);
        let clipped = if clean.len() > limit {
            let mut head = limit / 4;
            while head > 0 && !clean.is_char_boundary(head) {
                head -= 1;
            }
            let tail_budget = limit.saturating_sub(head);
            let mut tail = clean.len().saturating_sub(tail_budget);
            while tail < clean.len() && !clean.is_char_boundary(tail) {
                tail += 1;
            }
            format!(
                "{}…（省略 {} 字节）…{}",
                &clean[..head],
                tail.saturating_sub(head),
                &clean[tail..]
            )
        } else {
            clean
        };
        serde_json::to_string(&clipped).unwrap_or_else(|_| format!("\"{}\"", HIDDEN))
    }

    /// 面向 UI 展示的单行脱敏截断（不包裹 JSON 引号，按字符数安全截断并折叠换行空白）。
    pub fn redact_clip(text: &str, active_secret: Option<&str>, max_chars: usize) -> String {
        let clean = Self::redact(text, active_secret);
        let collapsed: String = clean
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let max_chars = max_chars.max(8);
        let mut chars = collapsed.chars();
        let head: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() {
            format!("{head}…")
        } else {
            head
        }
    }
}

fn append_with_rotation(path: &Path, line: &[u8], limit: u64) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::metadata(path) {
        Ok(meta) if meta.len().saturating_add(line.len() as u64) > limit => {
            let previous = path.with_extension("previous.log");
            match fs::remove_file(&previous) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            fs::rename(path, previous)?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_active_secret_bearer_tokens_and_prefixes() {
        let diag = Diagnostics::default();
        let secret = "tm_live_9876543210abcdef";
        diag.record(
            format!("请求失败: Authorization: Bearer {secret} 且备用 sk-proj-1234567890abcdef"),
            Some(secret),
        );
        let events = diag.snapshot();
        assert_eq!(events.len(), 1);
        assert!(!events[0].contains(secret));
        assert!(!events[0].contains("sk-proj-1234567890abcdef"));
        assert!(events[0].contains("[已隐藏]"));

        // 无常见前缀的 experimental_bearer_token 凭据也必须自动脱敏
        let toml_err = "experimental_bearer_token = \"txxxCustomSecretToken99\" and {\"experimental_bearer_token\":\"anotherSecretVal\"}";
        let clean = Diagnostics::redact(toml_err, None);
        assert!(!clean.contains("txxxCustomSecretToken99"));
        assert!(!clean.contains("anotherSecretVal"));
        assert!(clean.contains("experimental_bearer_token = \"[已隐藏]\""));
        assert!(clean.contains("\"experimental_bearer_token\":\"[已隐藏]\""));
    }

    #[test]
    fn persists_redacted_setup_log_rotates_and_bounds_report_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let diag = Diagnostics::with_app_data(tmp.path());
        let log_path = diag.log_file_path().unwrap().to_path_buf();
        assert!(log_path.ends_with("logs/setup.log") || log_path.ends_with(r"logs\setup.log"));

        let secret = "sk-tm-super-secret-value-9999";
        diag.record_task_summary(
            DoctorTaskRecord {
                component: "orca".into(),
                stage: "install_desktop".into(),
                deterministic_error: format!("NSIS 退出码 2, key={secret}"),
                doctor_triggered: true,
                doctor_engine: Some("codex".into()),
                engine_source: Some("installed_standard".into()),
                trigger_code: None,
                post_verify_passed: Some(false),
                doctor_model: Some("gpt-5.2-codex".into()),
                outcome: "failed".into(),
                rounds: 1,
                exit_code: Some(1),
                elapsed_ms: 4320,
                summary: format!("stdout: trying repair with {secret}\nstderr: access denied"),
            },
            Some(secret),
        );
        assert_eq!(diag.run_tasks_snapshot().len(), 1);

        let disk = fs::read_to_string(&log_path).unwrap();
        assert!(disk.contains("doctor.codex"));
        assert!(disk.contains("component=orca"));
        assert!(!disk.contains(secret));

        let report = diag.report_logs(Some(secret));
        assert!(report.contains("doctor.codex"));
        assert!(!report.contains(secret));
        assert!(serde_json::to_vec(&report).unwrap().len() <= REPORT_MAX_ENCODED_BYTES + 2);

        // 验证滚动日志只保留 setup.log 与 setup.previous.log
        let rot_dir = tmp.path().join("rot");
        let rot_log = rot_dir.join("setup.log");
        for chunk in [b"line-1\n".as_slice(), b"line-2\n", b"line-3\n"] {
            append_with_rotation(&rot_log, chunk, 10).unwrap();
        }
        assert_eq!(fs::read(&rot_log).unwrap(), b"line-3\n");
        assert_eq!(
            fs::read(rot_log.with_extension("previous.log")).unwrap(),
            b"line-2\n"
        );
    }

    #[test]
    fn excerpt_keeps_head_and_tail_on_char_boundaries() {
        let raw = format!(
            "头部上下文 key=sk-1234567890abcdef {} 末尾关键错误码 1618",
            "中".repeat(400)
        );
        let single_line = Diagnostics::excerpt(&raw, None, 160);
        let decoded: String = serde_json::from_str(&single_line).unwrap();
        assert!(decoded.starts_with("头部上下文 key=[已隐藏]"));
        assert!(decoded.ends_with("末尾关键错误码 1618"));
        assert!(decoded.contains("省略"));

        let plugin_leaked = Diagnostics::redact(
            "token=tmo_readonly_secret_1234567890 code=tm_oa_onetime_secret_1234567890",
            None,
        );
        assert!(!plugin_leaked.contains("tmo_"));
        assert!(!plugin_leaked.contains("tm_oa_"));
        assert_eq!(plugin_leaked, "token=[已隐藏] code=[已隐藏]");
    }
}
