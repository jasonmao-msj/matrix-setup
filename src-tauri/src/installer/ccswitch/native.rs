//! 原生客户端可以只有历史目录，没有供应商配置。只看目录是否非空，
//! 不读取会话、密钥文件或系统钥匙串。切换时只移除已确认的受管路由。
use super::*;

pub(super) struct Native {
    pub name: &'static str,
    pub label: &'static str,
    pub live: PathBuf,
    pub(super) id: ComponentId,
}

fn history_exists(dir: &Path) -> Option<bool> {
    match fs::read_dir(dir) {
        Ok(mut entries) => entries.next().transpose().ok().map(|item| item.is_some()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

// 已绑定任一角色的配置必须按普通供应商备份恢复。额外的未选中模型表不影响原生模式。
fn no_grok_override(doc: &DocumentMut) -> bool {
    doc.get("models").is_none_or(|roles| {
        roles.as_table_like().is_some_and(|r| {
            [
                "default",
                "session_summary",
                "web_search",
                "image_description",
            ]
            .iter()
            .all(|k| r.get(k).is_none())
        })
    })
}

fn valid_secret(raw: Option<&str>) -> bool {
    raw.is_some_and(|s| !s.trim().is_empty() && !contains_proxy_placeholder(s))
}

fn claude_default(doc: &Value) -> bool {
    !LEGACY_CLAUDE_TOP_LEVEL_KEYS
        .iter()
        .any(|key| doc.get(*key).is_some())
        && doc.get("env").is_none_or(|env| {
            env.as_object()
                .is_some_and(|map| !map.keys().any(|k| is_legacy_claude_provider_env_key(k)))
        })
}

// 限定为 apply_claude_env_entries 写入的字段，不按 ANTHROPIC_ 前缀清空用户偏好。
pub(super) fn managed_env(key: &str) -> bool {
    matches!(
        key,
        "ANTHROPIC_AUTH_TOKEN"
            | "ANTHROPIC_BASE_URL"
            | "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY"
            | "ANTHROPIC_DEFAULT_OPUS_MODEL"
            | "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"
            | "ANTHROPIC_DEFAULT_SONNET_MODEL"
            | "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"
            | "ANTHROPIC_DEFAULT_HAIKU_MODEL"
            | "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"
            | "ANTHROPIC_DEFAULT_FABLE_MODEL"
            | "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"
    )
}

impl Native {
    pub fn for_client(dirs: &CcSwitchConfigDirs, id: ComponentId) -> Option<Self> {
        let (name, label, live) = match id {
            ComponentId::Claude => (
                "Claude 官方",
                "claude-settings.json",
                dirs.claude_dir.join("settings.json"),
            ),
            ComponentId::Agy => (
                "Antigravity 官方",
                "agy-config.json",
                dirs.agy_config_dir.join("config.json"),
            ),
            ComponentId::Grok => (
                "Grok 官方",
                "grok-config.toml",
                dirs.grok_dir.join("config.toml"),
            ),
            _ => return None,
        };
        Some(Self {
            name,
            label,
            live,
            id,
        })
    }

    fn history(&self, home: &Path, dirs: &CcSwitchConfigDirs) -> PathBuf {
        match self.id {
            ComponentId::Claude => dirs.claude_dir.join("projects"),
            ComponentId::Agy => home.join(".gemini/antigravity-cli/conversations"),
            ComponentId::Grok => dirs.grok_dir.join("sessions"),
            _ => unreachable!(),
        }
    }

    // 在首次写入前区分全新安装。用户后来在受管入口创建的第一条会话不是旧官方环境。
    // 旧版没有此标记时，仍可依据原有会话目录找回入口。
    pub fn remember_fresh(
        home: &Path,
        dirs: &CcSwitchConfigDirs,
        id: ComponentId,
        backup: &Path,
    ) -> Result<(), String> {
        let Some(entry) = Self::for_client(dirs, id) else {
            return Ok(());
        };
        let marker = entry.fresh_marker(backup);
        if !entry.live.exists()
            && !marker.exists()
            && !entry.snapshot(backup).exists()
            && !backup.join(format!("{}.orig", entry.label)).exists()
            && history_exists(&entry.history(home, dirs)) == Some(false)
        {
            atomic_write_bytes(&marker, b"")?;
        }
        Ok(())
    }

    pub fn candidate(
        home: &Path,
        dirs: &CcSwitchConfigDirs,
        id: ComponentId,
        backup: &Path,
    ) -> Option<Self> {
        let entry = Self::for_client(dirs, id)?;
        if entry.fresh_marker(backup).exists()
            || history_exists(&entry.history(home, dirs)) != Some(true)
            || (id == ComponentId::Agy && backup.join("agy-cli-settings.json.orig").exists())
            || (id == ComponentId::Claude
                && backup.join("claude-settings.local.json.orig").exists())
        {
            return None;
        }
        let original = backup.join(format!("{}.orig", entry.label));
        entry.is_default(&original).then_some(entry)
    }

    pub fn is_default(&self, path: &Path) -> bool {
        match self.id {
            ComponentId::Claude => read_json_object(path).is_ok_and(|doc| claude_default(&doc)),
            ComponentId::Agy => {
                read_json_object(path).is_ok_and(|doc| doc.get("gateway").is_none())
            }
            ComponentId::Grok => read_optional_config(path)
                .ok()
                .and_then(|raw| {
                    raw.trim_start_matches('\u{feff}')
                        .parse::<DocumentMut>()
                        .ok()
                })
                .is_some_and(|doc| no_grok_override(&doc)),
            _ => false,
        }
    }

    pub fn snapshot(&self, backup: &Path) -> PathBuf {
        backup.join(format!("{}.tm", self.label))
    }

    fn scope(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(self.live.as_os_str().as_encoded_bytes())
        )
    }

    pub fn fresh_marker(&self, backup: &Path) -> PathBuf {
        backup.join(format!("{}.{}.fresh", self.label, self.scope()))
    }

    pub fn save_snapshot(&self, backup: &Path, data: &[u8]) -> Result<(), String> {
        let origin = backup.join(format!("{}.tm-dir", self.label));
        // 先使旧快照失效。任一步中断都不能把不同目录的凭据关联起来。
        atomic_write_bytes(&origin, b"")?;
        atomic_write_bytes(&self.snapshot(backup), data)?;
        atomic_write_bytes(&origin, self.scope().as_bytes())
    }

    pub fn same_directory(&self, backup: &Path) -> bool {
        fs::read_to_string(backup.join(format!("{}.tm-dir", self.label)))
            .is_ok_and(|value| value == self.scope())
    }

    pub fn extra_settings_clear(&self, home: &Path, dirs: &CcSwitchConfigDirs) -> bool {
        match self.id {
            ComponentId::Claude => self.is_default(&dirs.claude_dir.join("settings.local.json")),
            ComponentId::Agy => {
                read_json_object(&home.join(".gemini/antigravity-cli/settings.json"))
                    .is_ok_and(|doc| doc.get("modelProvider").is_none())
            }
            _ => true,
        }
    }

    // 在原配置槽位没有已有卡片时，写入不含授权信息的空卡。绝不把无关的中转卡设为当前。
    pub fn ensure_card(&self, db: &Path, app: &str) -> Result<(), String> {
        if !db.is_file() {
            return Ok(());
        }
        let conn = Connection::open(db).map_err(|_| "无法打开 CC Switch 数据库".to_owned())?;
        let table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='providers')",
            [], |r| r.get(0),
        ).map_err(|_| "无法读取 CC Switch 配置".to_owned())?;
        if !table {
            return Ok(());
        }
        conn.execute(
            "INSERT OR IGNORE INTO providers (id,app_type,name,settings_config,website_url,created_at,meta,is_current,in_failover_queue)
             VALUES (?1,?2,?3,'{}','',0,'{}',0,0)",
            params![PRE_INSTALL_PROVIDER_ID, app, self.name],
        ).map_err(|_| "无法记录官方供应商".to_owned())?;
        Ok(())
    }

    pub fn remove_managed(&self, gateway: &str) -> Result<bool, String> {
        let raw = read_optional_config(&self.live)?;
        let updated = match self.id {
            ComponentId::Claude if is_claude_json_token_matrix(&raw, gateway) => {
                let mut doc = read_json_object(&self.live)?;
                let env = doc["env"].as_object_mut().ok_or("Claude env 格式有误")?;
                env.retain(|k, _| !managed_env(k));
                if env.is_empty() {
                    doc.as_object_mut().unwrap().remove("env");
                }
                if !claude_default(&doc) {
                    return Err("Claude 另有登录或供应商设置，请核对后再切回官方".into());
                }
                json_bytes(doc)?
            }
            ComponentId::Agy if is_agy_json_token_matrix(&raw, gateway) => {
                let mut doc = read_json_object(&self.live)?;
                doc.as_object_mut().unwrap().remove("gateway");
                json_bytes(doc)?
            }
            ComponentId::Grok if is_grok_toml_token_matrix(&raw, gateway) => {
                let clean = strip_grok_sections(&raw, gateway, false);
                if !clean
                    .parse::<DocumentMut>()
                    .is_ok_and(|doc| no_grok_override(&doc))
                {
                    return Err("Grok 存在可能覆盖官方地址的自定义模型，请先核对原服务商".into());
                }
                clean.into_bytes()
            }
            _ => return Ok(false),
        };
        if updated.is_empty() {
            fs::remove_file(&self.live).map_err(|_| "无法清除受管配置".to_owned())?;
        } else {
            atomic_write_bytes(&self.live, &updated)?;
        }
        Ok(true)
    }

    // 无数据库冷启动时，快照只提供原受管路由，不覆盖用户切走后新增的权限、插件或工具。
    pub fn restore_snapshot(&self, backup: &Path, gateway: &str) -> Result<bool, String> {
        if !self.same_directory(backup) || !self.is_default(&self.live) {
            return Err("配置目录或当前供应商已变更，无法安全使用缓存，请重新连接账号".into());
        }
        let path = self.snapshot(backup);
        let raw = read_optional_config(&path)?;
        let merged = match self.id {
            ComponentId::Claude if is_claude_json_token_matrix(&raw, gateway) => {
                let snapshot = read_json_object(&path)?;
                if !valid_secret(
                    snapshot
                        .pointer("/env/ANTHROPIC_AUTH_TOKEN")
                        .and_then(Value::as_str),
                ) {
                    return Err("Claude 缓存缺少有效凭据，请重新连接账号".into());
                }
                let mut live = read_json_object(&self.live)?;
                let env = live
                    .as_object_mut()
                    .unwrap()
                    .entry("env")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or("Claude env 格式有误")?;
                for (k, v) in snapshot["env"].as_object().ok_or("Claude 快照无效")? {
                    if managed_env(k) {
                        env.insert(k.clone(), v.clone());
                    }
                }
                json_bytes(live)?
            }
            ComponentId::Agy if is_agy_json_token_matrix(&raw, gateway) => {
                let mut live = read_json_object(&self.live)?;
                let mut snapshot = read_json_object(&path)?;
                if !valid_secret(snapshot.pointer("/gateway/apiKey").and_then(Value::as_str)) {
                    return Err("Antigravity 缓存缺少有效凭据，请重新连接账号".into());
                }
                live["gateway"] = snapshot["gateway"].take();
                json_bytes(live)?
            }
            ComponentId::Grok if is_grok_toml_token_matrix(&raw, gateway) => {
                let snap = raw.parse::<DocumentMut>().map_err(|_| "Grok 快照无效")?;
                let model = snap
                    .get("models")
                    .and_then(|roles| roles.get("default"))
                    .and_then(Item::as_str)
                    .map(str::trim)
                    .ok_or("Grok 模型名无效")?;
                let key = snap
                    .get("model")
                    .and_then(|models| models.get(model))
                    .and_then(|entry| entry.get("api_key"))
                    .and_then(Item::as_str)
                    .filter(|key| valid_secret(Some(key)))
                    .ok_or("Grok 快照缺少凭据")?;
                build_grok_config_toml(
                    &read_optional_config(&self.live)?,
                    key,
                    model,
                    &format!(
                        "{}/v1",
                        gateway.trim_end_matches('/').trim_end_matches("/v1")
                    ),
                )?
                .into_bytes()
            }
            _ => return Ok(false),
        };
        atomic_write_bytes(&self.live, &merged)?;
        Ok(true)
    }
}

fn json_bytes(doc: Value) -> Result<Vec<u8>, String> {
    if doc.as_object().is_some_and(|m| m.is_empty()) {
        return Ok(Vec::new());
    }
    serde_json::to_vec_pretty(&doc).map_err(|_| "配置序列化失败".to_owned())
}

/// 桌面端冷启动没有模型规划时，只有与当前账号及受管端点一致的卡片或快照可用。
pub(super) fn verify_cached_identity(
    id: ComponentId,
    card: Option<&str>,
    backup: &Path,
    expected: &str,
    gateway: &str,
) -> Result<(), String> {
    let stale = "缓存与当前账号不匹配，请联网重新登录后再切换";
    if !valid_secret(Some(expected)) {
        return Err(stale.into());
    }
    let source = match card {
        Some(value) => value.to_owned(),
        None => read_optional_config(&backup.join(match id {
            ComponentId::Claude => "claude-settings.json.tm",
            ComponentId::Agy => "agy-config.json.tm",
            ComponentId::Grok => "grok-config.toml.tm",
            ComponentId::Codex => "codex-config.toml.tm",
            _ => return Err(stale.into()),
        }))?,
    };
    let json = serde_json::from_str::<Value>(&source).ok();
    let config = if card.is_some() {
        json.as_ref()
            .and_then(|v| v.get("config"))
            .and_then(Value::as_str)
            .unwrap_or("")
    } else {
        &source
    };
    let toml = config.parse::<DocumentMut>().ok();
    let key = match id {
        ComponentId::Claude if is_claude_json_token_matrix(&source, gateway) => json
            .as_ref()
            .and_then(|v| v.pointer("/env/ANTHROPIC_AUTH_TOKEN"))
            .and_then(Value::as_str),
        ComponentId::Agy if is_agy_json_token_matrix(&source, gateway) => json
            .as_ref()
            .and_then(|v| v.pointer("/gateway/apiKey"))
            .and_then(Value::as_str),
        ComponentId::Codex if is_codex_toml_token_matrix(config, gateway) => toml
            .as_ref()
            .and_then(codex::provider)
            .and_then(|p| p.get("experimental_bearer_token"))
            .and_then(Item::as_str),
        ComponentId::Grok if is_grok_toml_token_matrix(config, gateway) => {
            toml.as_ref().and_then(|doc| {
                let model = doc.get("models")?.get("default")?.as_str()?.trim();
                doc.get("model")?.get(model)?.get("api_key")?.as_str()
            })
        }
        _ => None,
    };
    if key.map(crate::credential::key_fingerprint)
        != Some(crate::credential::key_fingerprint(expected))
    {
        return Err(stale.into());
    }
    Ok(())
}
