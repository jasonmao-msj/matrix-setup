use sha2::{Digest, Sha256};
use std::sync::{LazyLock, Mutex};
use zeroize::Zeroizing;

const SERVICE: &str = "com.tokenmatrix.setup";
const ACCOUNT: &str = "api-key";

static SESSION_KEY: LazyLock<Mutex<Option<Zeroizing<String>>>> =
    LazyLock::new(|| Mutex::new(None));

fn ephemeral_only() -> bool {
    std::env::var_os("MATRIX_SETUP_AUTORUN_RESULT").is_some()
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

pub fn load_api_key() -> Result<Option<Zeroizing<String>>, String> {
    {
        let guard = SESSION_KEY.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return Ok(Some(existing.clone()));
        }
    }
    if ephemeral_only() {
        return Ok(None);
    }
    let entry = match keyring::Entry::new(SERVICE, ACCOUNT) {
        Ok(entry) => entry,
        Err(_) => return Ok(None),
    };
    match entry.get_password() {
        Ok(secret) if !secret.trim().is_empty() => {
            let z = Zeroizing::new(secret);
            let mut guard = SESSION_KEY.lock().unwrap();
            *guard = Some(z.clone());
            Ok(Some(z))
        }
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Ok(None),
    }
}

pub fn delete_api_key() -> Result<(), String> {
    {
        let mut guard = SESSION_KEY.lock().unwrap();
        *guard = None;
    }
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

pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "********".into();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}••••{suffix}")
}
