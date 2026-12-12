use zeroize::Zeroizing;

const SERVICE: &str = "com.tokenmatrix.setup";
const ACCOUNT: &str = "api-key";

pub fn save_api_key(key: &str) -> Result<(), String> {
    let trimmed = key.trim();
    if trimmed.len() < 12 || trimmed.chars().any(char::is_whitespace) {
        return Err("API Key 格式无效，请检查后重新输入".into());
    }
    let entry = keyring::Entry::new(SERVICE, ACCOUNT).map_err(|e| format!("无法初始化系统凭据存储: {e}"))?;
    entry
        .set_password(trimmed)
        .map_err(|e| format!("无法保存密钥至系统密钥环: {e}"))
}

pub fn load_api_key() -> Result<Option<Zeroizing<String>>, String> {
    let entry = keyring::Entry::new(SERVICE, ACCOUNT).map_err(|e| format!("无法访问系统凭据存储: {e}"))?;
    match entry.get_password() {
        Ok(secret) if !secret.trim().is_empty() => Ok(Some(Zeroizing::new(secret))),
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("读取系统密钥环失败: {e}")),
    }
}

pub fn delete_api_key() -> Result<(), String> {
    let entry = keyring::Entry::new(SERVICE, ACCOUNT).map_err(|e| format!("无法访问系统凭据存储: {e}"))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("移除系统密钥环凭据失败: {e}")),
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
