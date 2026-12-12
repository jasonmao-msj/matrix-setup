use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const MAX_EVENTS: usize = 120;

#[derive(Clone, Default)]
pub struct Diagnostics {
    events: Arc<Mutex<VecDeque<String>>>,
}

impl Diagnostics {
    pub fn record(&self, message: impl Into<String>, secret: Option<&str>) {
        let sanitized = redact(&message.into(), secret);
        let mut queue = self.events.lock().unwrap();
        if queue.len() >= MAX_EVENTS {
            queue.pop_front();
        }
        queue.push_back(sanitized);
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.events.lock().unwrap().iter().cloned().collect()
    }
}

pub fn redact(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_owned();
    if let Some(s) = secret.map(str::trim).filter(|s| s.len() >= 8) {
        out = out.replace(s, "[REDACTED_KEY]");
    }
    if let Some(home) = dirs::home_dir() {
        if let Some(home_str) = home.to_str().filter(|h| !h.is_empty()) {
            out = out.replace(home_str, "~");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_active_secret() {
        let raw = "connecting with sk-tm-1234567890abcdef failed";
        let clean = redact(raw, Some("sk-tm-1234567890abcdef"));
        assert!(!clean.contains("sk-tm-1234567890abcdef"));
        assert!(clean.contains("[REDACTED_KEY]"));
    }
}
