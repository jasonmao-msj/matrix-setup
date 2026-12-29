use sha2::{Digest, Sha256};
use std::sync::{LazyLock, Mutex};
use zeroize::Zeroizing;

const SERVICE: &str = "com.tokenmatrix.setup";
const ACCOUNT: &str = "api-key";
const EMAIL_ACCOUNT: &str = "account-email";
const NICKNAME_ACCOUNT: &str = "account-nickname";

static SESSION_KEY: LazyLock<Mutex<Option<Zeroizing<String>>>> =
    LazyLock::new(|| Mutex::new(None));
static SESSION_EMAIL: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static SESSION_NICKNAME: LazyLock<Mutex<Option<String>>> =
    LazyLock::new(|| Mutex::new(None));
static LAST_KEYRING_ERROR: LazyLock<Mutex<Option<String>>> =
    LazyLock::new(|| Mutex::new(None));

#[derive(Debug, Clone)]
pub enum CredentialLoadOutcome {
    Found(Zeroizing<String>),
    NotFound,
    AccessError(String),
}

/// 读取并清空最近一次系统钥匙串读取异常摘要（已脱敏，不含任何密钥）。
pub fn take_last_keyring_error() -> Option<String> {
    LAST_KEYRING_ERROR.lock().unwrap().take()
}

fn ephemeral_only() -> bool {
    cfg!(test) || std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some()
}

pub fn validate_api_key(raw: &str) -> Result<Zeroizing<String>, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 8 || trimmed.len() > 4096 || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("API Key 格式无效（需为无空白的 ASCII 可见字符），请检查后重新输入".into());
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

pub fn key_fingerprint(raw: &str) -> String {
    let digest = Sha256::digest(raw.trim().as_bytes());
    format!("{:x}", digest)
}

pub fn save_api_key(key: &str) -> Result<(), String> {
    let validated = validate_api_key(key)?;
    {
        let mut guard = SESSION_KEY.lock().unwrap();
        *guard = Some(validated.clone());
    }
    if ephemeral_only() {
        return Ok(());
    }
    if let Ok(entry) = keyring::Entry::new(SERVICE, ACCOUNT) {
        let _ = entry.set_password(&validated);
    }
    Ok(())
}

pub fn load_api_key_with_status() -> CredentialLoadOutcome {
    {
        let guard = SESSION_KEY.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return CredentialLoadOutcome::Found(existing.clone());
        }
    }
    if ephemeral_only() {
        return CredentialLoadOutcome::NotFound;
    }
    let entry = match keyring::Entry::new(SERVICE, ACCOUNT) {
        Ok(entry) => entry,
        Err(e) => {
            let msg = format!("初始化系统密钥环入口失败: {e}");
            *LAST_KEYRING_ERROR.lock().unwrap() = Some(msg.clone());
            return CredentialLoadOutcome::AccessError(msg);
        }
    };
    match entry.get_password() {
        Ok(secret) if !secret.trim().is_empty() => {
            let z = Zeroizing::new(secret);
            let mut guard = SESSION_KEY.lock().unwrap();
            *guard = Some(z.clone());
            *LAST_KEYRING_ERROR.lock().unwrap() = None;
            CredentialLoadOutcome::Found(z)
        }
        Ok(_) | Err(keyring::Error::NoEntry) => {
            *LAST_KEYRING_ERROR.lock().unwrap() = None;
            CredentialLoadOutcome::NotFound
        }
        Err(e) => {
            #[cfg(target_os = "linux")]
            let msg = format!("读取系统密钥环（Secret Service）凭据受阻（将使用当前会话凭据继续）: {e}");
            #[cfg(not(target_os = "linux"))]
            let msg = format!("读取系统密钥环凭据受阻（可能是升级后系统钥匙串授权变更）: {e}");
            *LAST_KEYRING_ERROR.lock().unwrap() = Some(msg.clone());
            CredentialLoadOutcome::AccessError(msg)
        }
    }
}

pub fn load_api_key() -> Result<Option<Zeroizing<String>>, String> {
    match load_api_key_with_status() {
        CredentialLoadOutcome::Found(z) => Ok(Some(z)),
        CredentialLoadOutcome::NotFound | CredentialLoadOutcome::AccessError(_) => Ok(None),
    }
}

pub fn delete_api_key() -> Result<(), String> {
    {
        let mut guard = SESSION_KEY.lock().unwrap();
        *guard = None;
    }
    delete_account_email();
    delete_account_nickname();
    if ephemeral_only() {
        return Ok(());
    }
    if let Ok(entry) = keyring::Entry::new(SERVICE, ACCOUNT) {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(format!("移除系统密钥环凭据失败: {e}")),
        }
    }
    Ok(())
}

/// 仅持久化展示用的登录账号邮箱（绝不存储用户密码）。
pub fn save_account_email(email: &str) {
    let cleaned = email.trim().to_ascii_lowercase();
    if cleaned.is_empty() || cleaned.len() > 254 {
        return;
    }
    {
        let mut guard = SESSION_EMAIL.lock().unwrap();
        *guard = Some(cleaned.clone());
    }
    if ephemeral_only() {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(SERVICE, EMAIL_ACCOUNT) {
        let _ = entry.set_password(&cleaned);
    }
}

pub fn load_account_email() -> Option<String> {
    {
        let guard = SESSION_EMAIL.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return Some(existing.clone());
        }
    }
    if ephemeral_only() {
        return None;
    }
    let entry = keyring::Entry::new(SERVICE, EMAIL_ACCOUNT).ok()?;
    match entry.get_password() {
        Ok(val) if !val.trim().is_empty() => {
            let cleaned = val.trim().to_owned();
            let mut guard = SESSION_EMAIL.lock().unwrap();
            *guard = Some(cleaned.clone());
            Some(cleaned)
        }
        _ => None,
    }
}

pub fn delete_account_email() {
    {
        let mut guard = SESSION_EMAIL.lock().unwrap();
        *guard = None;
    }
    if ephemeral_only() {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(SERVICE, EMAIL_ACCOUNT) {
        let _ = entry.delete_credential();
    }
}

/// 仅持久化展示用的账号昵称/用户名（绝不存储用户密码）。
pub fn save_account_nickname(nickname: &str) {
    let cleaned = nickname.trim();
    if cleaned.is_empty() || cleaned.chars().count() > 128 {
        return;
    }
    let owned = cleaned.to_owned();
    {
        let mut guard = SESSION_NICKNAME.lock().unwrap();
        *guard = Some(owned.clone());
    }
    if ephemeral_only() {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(SERVICE, NICKNAME_ACCOUNT) {
        let _ = entry.set_password(&owned);
    }
}

pub fn load_account_nickname() -> Option<String> {
    {
        let guard = SESSION_NICKNAME.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return Some(existing.clone());
        }
    }
    if ephemeral_only() {
        return None;
    }
    let entry = keyring::Entry::new(SERVICE, NICKNAME_ACCOUNT).ok()?;
    match entry.get_password() {
        Ok(val) if !val.trim().is_empty() => {
            let cleaned = val.trim().to_owned();
            let mut guard = SESSION_NICKNAME.lock().unwrap();
            *guard = Some(cleaned.clone());
            Some(cleaned)
        }
        _ => None,
    }
}

pub fn delete_account_nickname() {
    {
        let mut guard = SESSION_NICKNAME.lock().unwrap();
        *guard = None;
    }
    if ephemeral_only() {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(SERVICE, NICKNAME_ACCOUNT) {
        let _ = entry.delete_credential();
    }
}

pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "********".into();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}••••{suffix}")
}

pub fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return "***".into();
    };
    let chars: Vec<char> = local.chars().collect();
    let prefix: String = match chars.len() {
        0 => String::new(),
        1 => chars[..1].iter().collect(),
        _ => chars[..2].iter().collect(),
    };
    format!("{prefix}***@{domain}")
}
