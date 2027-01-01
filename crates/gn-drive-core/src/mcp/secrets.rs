//! Keeps credentials out of what goes to the model and what comes from it.

use crate::rpc::redact::sanitize;
use serde_json::Value;

const MASK: &str = "***";

/// An rclone option or field name whose value is a credential, or a command
/// rclone would run.
pub fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase().replace('-', "_");
    matches!(
        n.as_str(),
        "pass"
            | "password"
            | "password2"
            | "passwd"
            | "passphrase"
            | "secret"
            | "token"
            | "key"
            | "key_pem"
            | "key_file_pass"
            | "sas_url"
            | "service_account_credentials"
            | "authorization"
            | "headers"
            | "cookies"
            | "ssh"
            | "bearer_token_command"
            | "password_command"
            | "oldpassword"
            | "newpassword"
    ) || n.ends_with("_token")
        || n.ends_with("_secret")
        || n.ends_with("_password")
        || n.ends_with("_pass")
        || n.ends_with("_key")
        || n.ends_with("secret_access_key")
}

/// Mask secret-named strings and credential-looking text anywhere in `v`.
pub fn redact(v: &mut Value) {
    match v {
        Value::String(s) => {
            let clean = sanitize(s);
            if clean != *s {
                *s = clean;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact),
        Value::Object(m) => {
            for (k, v) in m.iter_mut() {
                match v {
                    Value::String(s) if !s.is_empty() && is_secret_name(k) => *s = MASK.into(),
                    _ => redact(v),
                }
            }
        }
        _ => {}
    }
}

/// A value that was masked by [`redact`] and must not be written back.
pub fn has_mask(v: &Value) -> bool {
    match v {
        Value::String(s) => s == MASK || s.contains("=***"),
        Value::Array(a) => a.iter().any(has_mask),
        Value::Object(m) => m.values().any(has_mask),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_by_name_and_by_text() {
        let mut v = json!({
            "token": "abc123",
            "client_secret": "s",
            "isPassword": true,
            "name": "pass",
            "lines": ["password=hunter2 ok", "https://u:pw@host/x"],
        });
        redact(&mut v);
        let text = v.to_string();
        for leaked in ["abc123", "hunter2", "u:pw"] {
            assert!(!text.contains(leaked), "{leaked} in {text}");
        }
        assert_eq!(v["isPassword"], true);
        assert_eq!(v["name"], "pass");
        assert!(has_mask(&v));
    }

    #[test]
    fn secret_names() {
        for n in [
            "pass",
            "secret_access_key",
            "Application_Key",
            "client-secret",
            "ssh",
        ] {
            assert!(is_secret_name(n), "{n}");
        }
        for n in ["user", "host", "url", "access_key_id", "key_file", "remote"] {
            assert!(!is_secret_name(n), "{n}");
        }
    }
}
