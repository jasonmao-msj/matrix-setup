//! 切换供应商只调整配置。Codex 自己维护会话、索引与登录刷新。
use super::*;

pub(super) const CHATGPT_CARD: &str = "matrix-setup-chatgpt";
pub(super) const ALTERNATE_ID: &str = "TokenMatrixSetup";

pub(super) fn active(doc: &DocumentMut) -> Option<&str> {
    if let Some(profile) = doc.get("profile").and_then(Item::as_str) {
        if let Some(id) = doc.get("profiles")?.get(profile)?.get("model_provider") {
            return id.as_str();
        }
    }
    doc.get("model_provider").and_then(Item::as_str)
}

pub(super) fn provider(doc: &DocumentMut) -> Option<&Item> {
    doc.get("model_providers")?.get(active(doc)?)
}

pub(super) fn points_to_gateway(item: &Item, gateway: &str) -> bool {
    let Some(url) = item.get("base_url").and_then(Item::as_str) else {
        return false;
    };
    matches_gateway(url, gateway)
}

pub(super) fn managed(raw: &str, gateway: &str) -> bool {
    let Ok(doc) = raw.trim_start_matches('\u{feff}').parse::<DocumentMut>() else {
        return false;
    };
    provider(&doc).is_some_and(|entry| points_to_gateway(entry, gateway))
}

// 保留已安装用户的供应商 ID，避免把同名中转站下的历史归给受管网关。
pub(super) fn install_id(doc: &DocumentMut, gateway: &str) -> Result<&'static str, String> {
    let entries = doc.get("model_providers");
    if entries.is_some_and(|item| !item.is_table_like()) {
        return Err("Codex model_providers 格式有误，已保留原文件".into());
    }
    let slots = [CODEX_PROVIDER_ID, ALTERNATE_ID];
    for slot in slots {
        if entries
            .and_then(|e| e.get(slot))
            .is_some_and(|entry| points_to_gateway(entry, gateway))
        {
            return Ok(slot);
        }
    }
    slots
        .into_iter()
        .find(|slot| entries.and_then(|e| e.get(slot)).is_none())
        .ok_or_else(|| "Codex 的受管供应商名称都已被占用，已保留原配置".to_owned())
}

pub(super) fn chatgpt_login(dir: &Path) -> bool {
    // 不获取系统钥匙串内容。只判断本地登录文件类型，不向 DB、备份或界面复制登录信息。
    if !dir.join("auth.json").exists() {
        // 只检查存储偏好，不打开系统密码库。会话是否仍有效由客户端登录时判断。
        return fs::read_to_string(dir.join("config.toml"))
            .ok()
            .and_then(|s| s.parse::<DocumentMut>().ok())
            .is_some_and(|doc| {
                matches!(
                    doc.get("cli_auth_credentials_store").and_then(Item::as_str),
                    Some("keyring" | "auto")
                )
            });
    }
    fs::read_to_string(dir.join("auth.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}')).ok())
        .is_some_and(|auth| {
            auth.get("auth_mode")
                .and_then(Value::as_str)
                .is_none_or(|mode| mode == "chatgpt")
                && auth.get("tokens").is_some_and(Value::is_object)
                && !auth
                    .get("OPENAI_API_KEY")
                    .and_then(Value::as_str)
                    .is_some_and(|k| !k.is_empty())
        })
}

pub(super) fn native_config(raw: &str) -> bool {
    let Ok(doc) = raw.trim_start_matches('\u{feff}').parse::<DocumentMut>() else {
        return false;
    };
    let mut doc = doc;
    project_legacy_profile(&mut doc).is_ok()
        && active(&doc).is_none_or(|id| id == "openai")
        && doc
            .get("model_providers")
            .and_then(|entries| entries.get("openai"))
            .is_none()
        && [
            "base_url",
            "openai_base_url",
            "chatgpt_base_url",
            "experimental_bearer_token",
        ]
        .iter()
        .all(|key| doc.get(key).is_none())
}

// 只保留与路由无关的本地偏好。卡片不携带凭据时决不借用其他卡片的登录。
// 切回第三方卡片时也保留安装后新增的 MCP 和项目权限。
pub(super) fn with_local_settings(raw: &str, current: &str) -> Result<String, String> {
    let parse = |s: &str| {
        s.trim_start_matches('\u{feff}')
            .parse::<DocumentMut>()
            .map_err(|_| "Codex 配置格式有误，未覆盖原文件".to_string())
    };
    let mut dest = parse(raw)?;
    let live = parse(current)?;
    let mut changed = project_legacy_profile(&mut dest)?;
    for key in [
        "mcp_servers",
        "projects",
        "history",
        "permissions",
        "sandbox_mode",
        "approval_policy",
        "approvals_reviewer",
        "tui",
        "notify",
        "cli_auth_credentials_store",
    ] {
        if let Some(value) = live.get(key) {
            // 不能用 Item::to_string 判断隐式父表相等，子表可能不同。
            dest[key] = value.clone();
            changed = true;
        }
    }
    // 保留用户主动限制网络的配置，不能把旧版安装器自动开启的网络带回原配置。
    if let Some(sandbox) = live.get("sandbox_workspace_write") {
        if sandbox.get("network_access").and_then(Item::as_bool) == Some(false) {
            dest["sandbox_workspace_write"] = sandbox.clone();
            changed = true;
        }
    }
    Ok(if changed {
        dest.to_string()
    } else {
        raw.to_owned()
    })
}

pub(super) fn write_card(dir: &Path, raw: &str) -> Result<(), String> {
    let path = dir.join("config.toml");
    let merged = with_local_settings(raw, &read_optional_config(&path)?)?;
    if merged.trim().is_empty() {
        if path.is_file() {
            fs::remove_file(&path).map_err(|_| "无法切回 Codex 官方配置".to_owned())?;
        }
        return Ok(());
    }
    atomic_write_bytes(&path, merged.as_bytes())
}

pub(super) fn card_credentials(
    raw: &str,
    auth: Option<&Value>,
    dir: &Path,
) -> Result<String, String> {
    let Some(auth) = auth.filter(|a| a.as_object().is_some_and(|m| !m.is_empty())) else {
        return Ok(raw.to_owned());
    };
    if auth.get("tokens").is_some_and(Value::is_object)
        || auth.get("auth_mode").and_then(Value::as_str) == Some("chatgpt")
    {
        // 不把数据库里的过期登录快照写回，也不把官方身份附到第三方卡片。
        if native_config(raw) && chatgpt_login(dir) {
            return Ok(raw.to_owned());
        }
        return Err("请先在 Codex 中确认官方登录，再切回对应供应商".into());
    }
    let Some(key) = auth
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .filter(|k| !k.trim().is_empty())
    else {
        return Ok(raw.to_owned());
    };
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|_| "供应商卡片配置格式有误".to_owned())?;
    let Some(provider) = active(&doc).map(str::to_owned) else {
        return Err("该卡片使用全局 API Key，请使用带独立端点的供应商配置".into());
    };
    let Some(entry) = doc
        .get_mut("model_providers")
        .and_then(|p| p.get_mut(&provider))
        .and_then(Item::as_table_like_mut)
        .filter(|entry| {
            entry
                .get("base_url")
                .and_then(Item::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
    else {
        return Err("未找到该卡片的独立端点，已保留现有登录".into());
    };
    if entry.get("env_key").is_none() && entry.get("experimental_bearer_token").is_none() {
        entry.insert("experimental_bearer_token", value(key));
        entry.insert("requires_openai_auth", value(false));
    }
    Ok(doc.to_string())
}

// 切回原生登录可能使当前配置不再包含任何自定义供应商。下次安装或切回时，
// 用首次备份确认保留槽位，不能因为当前表为空就复用中转商原来的 OpenAI 名称。
pub(super) fn respect_original_slot(
    live: &str,
    original: &Path,
    gateway: &str,
) -> Result<String, String> {
    let Some(old) = read_optional_config(original)?
        .trim_start_matches('\u{feff}')
        .parse::<DocumentMut>()
        .ok()
        .and_then(|doc| doc.get("model_providers")?.get(CODEX_PROVIDER_ID).cloned())
        .filter(|item| !points_to_gateway(item, gateway))
    else {
        return Ok(live.to_owned());
    };
    let mut current = live
        .trim_start_matches('\u{feff}')
        .parse::<DocumentMut>()
        .map_err(|_| "Codex 配置格式有误，未覆盖原文件".to_owned())?;
    if !current.contains_key("model_providers") {
        current["model_providers"] = Item::Table(Table::new());
    }
    let entries = current["model_providers"]
        .as_table_like_mut()
        .ok_or_else(|| "Codex 供应商配置格式有误，未覆盖原文件".to_owned())?;
    if entries
        .get(CODEX_PROVIDER_ID)
        .is_none_or(|item| points_to_gateway(item, gateway))
    {
        entries.insert(CODEX_PROVIDER_ID, old);
    }
    Ok(current.to_string())
}

pub(super) fn uses_alternate(dir: &Path) -> bool {
    fs::read_to_string(dir.join("config.toml"))
        .ok()
        .and_then(|s| s.parse::<DocumentMut>().ok())
        .is_some_and(|doc| active(&doc) == Some(ALTERNATE_ID))
}

pub(super) fn alternate_card(raw: &str) -> Result<String, rusqlite::Error> {
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let entries = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let slot = entries
        .remove(CODEX_PROVIDER_ID)
        .ok_or(rusqlite::Error::InvalidQuery)?;
    entries.insert(ALTERNATE_ID, slot);
    doc["model_provider"] = value(ALTERNATE_ID);
    Ok(doc.to_string())
}

// 安装后新增的 MCP 或项目权限不改变当前供应商，不能因此让原卡丢失高亮。
pub(super) fn same_route(live: &str, original: &str) -> bool {
    if live.trim() == original.trim() {
        return true;
    }
    let (Ok(mut a), Ok(mut b)) = (
        live.trim_start_matches('\u{feff}').parse::<DocumentMut>(),
        original
            .trim_start_matches('\u{feff}')
            .parse::<DocumentMut>(),
    ) else {
        return false;
    };
    if project_legacy_profile(&mut a).is_err()
        || project_legacy_profile(&mut b).is_err()
        || active(&a) != active(&b)
    {
        return false;
    }
    for key in [
        "profile",
        "base_url",
        "openai_base_url",
        "chatgpt_base_url",
        "experimental_bearer_token",
    ] {
        if a.get(key).and_then(Item::as_str) != b.get(key).and_then(Item::as_str) {
            return false;
        }
    }
    for key in ["base_url", "env_key", "experimental_bearer_token"] {
        if provider(&a).and_then(|p| p.get(key)).and_then(Item::as_str)
            != provider(&b).and_then(|p| p.get(key)).and_then(Item::as_str)
        {
            return false;
        }
    }
    true
}

// 新版 Codex 不能加载顶层 profile 选择器。把原来实际选中的配置投影到 Live，
// 用户的完整原文件仍保留在 .orig，其他 profile 不参与当前路由或凭据选择。
pub(super) fn project_legacy_profile(doc: &mut DocumentMut) -> Result<bool, String> {
    let Some(selected) = doc.remove("profile") else {
        return Ok(false);
    };
    let name = selected
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Codex profile 格式有误，请先检查原配置".to_owned())?;
    let Some(profile) = doc
        .get("profiles")
        .and_then(|p| p.get(name))
        .and_then(Item::as_table_like)
    else {
        // 无内嵌配置时，只接受已明确指定的原供应商，不能猜测目标端点。
        if doc.get("model_provider").and_then(Item::as_str).is_some() {
            return Ok(true);
        }
        return Err("无法确定 Codex 旧 profile 的供应商，请在原客户端指定配置后重试".into());
    };
    let items = profile
        .iter()
        .filter(|(key, _)| {
            matches!(
                *key,
                "model_provider"
                    | "model"
                    | "review_model"
                    | "model_reasoning_effort"
                    | "model_reasoning_summary"
                    | "model_verbosity"
                    | "model_context_window"
                    | "approval_policy"
                    | "approvals_reviewer"
                    | "sandbox_mode"
                    | "web_search"
                    | "service_tier"
                    | "personality"
                    | "cli_auth_credentials_store"
            )
        })
        .map(|(key, item)| (key.to_owned(), item.clone()))
        .collect::<Vec<_>>();
    for (key, item) in items {
        doc.as_table_mut().insert(&key, item);
    }
    // 未定义的旧中转 ID 不能静默回退到官方账号。
    if let Some(provider_id) = doc.get("model_provider").and_then(Item::as_str) {
        if !matches!(provider_id, "openai" | "ollama" | "lmstudio")
            && doc
                .get("model_providers")
                .and_then(|entries| entries.get(provider_id))
                .is_none()
        {
            return Err("Codex 旧 profile 缺少对应的供应商定义，请先恢复原端点".into());
        }
    }
    Ok(true)
}
