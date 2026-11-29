//! Error mapping for the watsonx.ai API.
//!
//! Errors are `{"errors": [{"code": "...", "message": "...", "more_info": "..."}], "trace": "...",
//! "status_code": N}` (<https://cloud.ibm.com/apidocs/watsonx-ai>); IAM errors use
//! `{"errorCode": "...", "errorMessage": "..."}`.

use std::time::Duration;

use nexura_core::error::NexuraError;
use nexura_core::http::safe_error_snippet;
use serde_json::Value;

/// Provider label used in every error.
pub const PROVIDER: &str = "watsonx";

fn extract(body: &str) -> (String, Option<String>) {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return (body.to_string(), None) };
    if let Some(e) = v.pointer("/errors/0") {
        let msg = e.get("message").and_then(Value::as_str).unwrap_or(body).to_string();
        return (msg, e.get("code").and_then(Value::as_str).map(String::from));
    }
    if let Some(m) = v.get("errorMessage").and_then(Value::as_str) {
        return (m.to_string(), v.get("errorCode").and_then(Value::as_str).map(String::from));
    }
    if let Some(m) = v.get("message").and_then(Value::as_str) {
        return (m.to_string(), None);
    }
    (body.to_string(), None)
}

/// Map a failed HTTP response to a typed error; every string in `secrets` is redacted.
pub fn from_http_error(status: u16, retry_after: Option<Duration>, body: &str, secrets: &[&str]) -> NexuraError {
    let (msg, code) = extract(body);
    let message = safe_error_snippet(&msg, secrets);
    let provider = PROVIDER.to_string();
    match status {
        401 | 403 => NexuraError::ProviderAuth { provider, message },
        429 => {
            let l = message.to_lowercase();
            NexuraError::ProviderRateLimited { provider, retry_after, quota_exceeded: l.contains("quota") || l.contains("token limit"), message }
        }
        s if s >= 500 => NexuraError::ProviderServer { provider, status: s, message },
        s => {
            let l = message.to_lowercase();
            if matches!(s, 400 | 413) && (l.contains("context length") || l.contains("token count") || l.contains("exceeds the maximum") || l.contains("too many tokens")) {
                NexuraError::ProviderContextLength { provider, message }
            } else {
                NexuraError::ProviderClient { provider, status: s, message, code }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        let body = r#"{"errors":[{"code":"invalid_request_entity","message":"bad field","more_info":"x"}],"trace":"t","status_code":400}"#;
        match from_http_error(400, None, body, &[]) {
            NexuraError::ProviderClient { status: 400, code, message, .. } => {
                assert_eq!(code.as_deref(), Some("invalid_request_entity"));
                assert_eq!(message, "bad field");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(from_http_error(401, None, r#"{"errors":[{"code":"authentication_token_not_valid","message":"x"}]}"#, &[]), NexuraError::ProviderAuth { .. }));
        let e = from_http_error(429, Some(Duration::from_secs(5)), "{}", &[]);
        assert_eq!(e.retry_after(), Some(Duration::from_secs(5)));
        assert!(matches!(from_http_error(503, None, "x", &[]), NexuraError::ProviderServer { status: 503, .. }));
        assert!(matches!(
            from_http_error(400, None, r#"{"errors":[{"code":"c","message":"Token count exceeds the maximum"}]}"#, &[]),
            NexuraError::ProviderContextLength { .. }
        ));
        assert!(matches!(from_http_error(400, None, r#"{"errorCode":"BXNIM0415E","errorMessage":"Provided API key could not be found"}"#, &[]), NexuraError::ProviderClient { .. }));
    }

    #[test]
    fn redaction() {
        let e = from_http_error(401, None, r#"{"errorMessage":"key abcSECRET123 invalid"}"#, &["abcSECRET123"]);
        assert!(!e.to_string().contains("abcSECRET123"));
    }
}
