//! Secret redaction for errors and outputs (port of `redact`, `scrub`, `secret_variants`).

use std::sync::OnceLock;

use base64::Engine;
use regex::Regex;
use serde_json::Value;

/// JSON auth-record fields that hold secrets.
pub const SECRET_FIELDS: &[&str] = &[
    "access_token",
    "refresh_token",
    "client_secret",
    "app_jwt",
    "jwt",
    "private_key",
    "token",
    "id_token",
];

const MASK: &str = "[redacted]";

fn token_patterns() -> &'static Vec<Regex> {
    static P: OnceLock<Vec<Regex>> = OnceLock::new();
    P.get_or_init(|| {
        [
            r"(?i)bearer\s+[A-Za-z0-9._~+/=\-]{8,}",
            r"(?i)basic\s+[A-Za-z0-9+/=]{12,}",
            r"\bxox[a-zA-Z]-[A-Za-z0-9-]{8,}",
            r"\bgh[pousr]_[A-Za-z0-9]{16,}",
            r"\bgithub_pat_[A-Za-z0-9_]{16,}",
            r"\bsk[-_][A-Za-z0-9_\-]{16,}",
            r"\b(?:AKIA|ASIA)[A-Z0-9]{12,}",
            r"\bya29\.[A-Za-z0-9._\-]{16,}",
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]*",
            r"(?i)(https?://)[^/\s:@]+:[^/\s@]+@",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("static redaction regex"))
        .collect()
    })
}

/// Redact known secret values and token-looking substrings from `text`.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut ordered: Vec<&String> = secrets.iter().filter(|s| s.len() >= 4).collect(); // shorter values would shred messages
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    ordered.dedup();
    let mut out = text.to_string();
    for s in ordered {
        out = out.replace(s.as_str(), MASK);
    }
    for re in token_patterns() {
        out = re.replace_all(&out, |c: &regex::Captures| match c.get(1) {
            Some(scheme) if re.as_str().starts_with("(?i)(https") => format!("{}{MASK}@", scheme.as_str()),
            _ => MASK.to_string(),
        })
        .into_owned();
    }
    out
}

/// Recursively redact every string inside a JSON value.
pub fn scrub(v: &Value, secrets: &[String]) -> Value {
    match v {
        Value::String(s) => Value::String(redact(s, secrets)),
        Value::Array(a) => Value::Array(a.iter().map(|x| scrub(x, secrets)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), scrub(x, secrets))).collect()),
        other => other.clone(),
    }
}

/// The secret plus derived forms (parts, base64) that must never leak.
pub fn secret_variants(secret: &str, split: bool) -> Vec<String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(secret.as_bytes());
    let mut forms: Vec<String> = vec![secret.to_string(), b64];
    if secret.trim_start().starts_with('{') {
        if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(secret) {
            for key in SECRET_FIELDS {
                if let Some(Value::String(v)) = m.get(*key) {
                    if !v.is_empty() {
                        forms.extend(secret_variants(v, false));
                    }
                }
            }
        }
    } else if split {
        if secret.contains("://") {
            if let Ok(u) = url::Url::parse(secret) {
                forms.extend(u.path().split('/').filter(|s| s.len() >= 8).map(str::to_string));
                if let Some(p) = u.password() {
                    if p.len() >= 4 {
                        forms.push(p.to_string());
                    }
                }
                if u.username().len() >= 4 {
                    forms.push(u.username().to_string());
                }
            }
        } else {
            forms.extend(secret.split(':').filter(|p| p.len() >= 4).map(str::to_string));
        }
    }
    forms.sort();
    forms.dedup();
    forms.retain(|s| !s.is_empty());
    forms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secret_and_patterns() {
        let s = vec!["hunter2-secret".to_string()];
        assert_eq!(redact("bad hunter2-secret here", &s), "bad [redacted] here");
        assert!(!redact("Authorization: Bearer abcdefghijklmnop", &[]).contains("abcdefghij"));
        assert!(!redact("tok xoxb-1234567890-abcdef", &[]).contains("xoxb-1234"));
        assert!(!redact("https://user:pw1234@host/x", &[]).contains("pw1234"));
    }

    #[test]
    fn variants_cover_parts_and_json_fields() {
        let v = secret_variants("AKIAEXAMPLE:topsecretkey", true);
        assert!(v.contains(&"topsecretkey".to_string()));
        let rec = r#"{"access_token":"tok-abcdef","refresh_token":"ref-xyz123"}"#;
        let v = secret_variants(rec, true);
        assert!(v.contains(&"tok-abcdef".to_string()) && v.contains(&"ref-xyz123".to_string()));
        let v = secret_variants("https://discord.com/api/webhooks/123456789/abcdefghijkl", true);
        assert!(v.contains(&"abcdefghijkl".to_string()));
    }

    #[test]
    fn scrub_walks_json() {
        let out = scrub(&serde_json::json!({"a": ["x secret1 y"], "n": 1}), &["secret1".to_string()]);
        assert_eq!(out["a"][0], "x [redacted] y");
    }
}
