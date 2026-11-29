//! Hardened JSON POST shared by the safety-model backends, OpenAI moderation and the Ollama
//! chat model. Everything goes through [`nexura_core::http::HttpTransport`].
//!
//! Fail closed and leak nothing: no compressed bodies are accepted (`Accept-Encoding: identity`
//! is sent and a `Content-Encoding` is refused, so a body cannot expand past the cap before it is
//! counted), at most [`MAX_RESPONSE_BYTES`] are read, the HTTP status must be 200 and the body
//! must be strict JSON (`NaN` is refused). Error details never contain the URL, a header or the
//! API key.

use std::time::Duration;

use futures::StreamExt;
use nexura_core::http::{HttpRequest, HttpTransport};
use serde_json::Value;

/// A reply body larger than this is refused (`ResponseTooLarge`) without being parsed.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// A transport or server failure, reported as an `error` verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallError {
    /// `TimeoutError`, `HTTPStatusError`, `MalformedResponse`, `ResponseTooLarge`, `ModelMismatch`...
    pub error_type: String,
    /// Short, content-free detail.
    pub detail: String,
}

impl CallError {
    /// Build an error.
    pub fn new(error_type: impl Into<String>, detail: impl Into<String>) -> Self {
        Self { error_type: error_type.into(), detail: detail.into() }
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.error_type, self.detail)
    }
}

impl std::error::Error for CallError {}

/// The variant name of a debug-printed error (`Timeout`, `Http`...), used as the error type.
pub(crate) fn error_type_of(e: &dyn std::fmt::Debug) -> String {
    let dbg = format!("{e:?}");
    let t: String = dbg.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    if t.is_empty() {
        "Error".into()
    } else {
        t
    }
}

/// POST `payload` as JSON and return the parsed JSON reply.
pub async fn post_json(transport: &dyn HttpTransport, url: &str, payload: &Value, timeout: Duration, api_key: Option<&str>) -> Result<Value, CallError> {
    let mut req = HttpRequest::post(url).header("accept", "application/json").header("accept-encoding", "identity").json(payload).timeout(Some(timeout));
    if let Some(k) = api_key.filter(|k| !k.is_empty()) {
        req = req.bearer(k);
    }
    let work = async {
        let resp = transport.send(req).await.map_err(|e| CallError::new(error_type_of(&e), "could not reach the server"))?;
        if let Some(enc) = resp.header("content-encoding") {
            let enc = enc.trim().to_ascii_lowercase();
            if !enc.is_empty() && enc != "identity" {
                return Err(CallError::new("UnsupportedEncoding", "compressed response refused"));
            }
        }
        let status = resp.status;
        let mut body = Vec::new();
        let mut stream = resp.body;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| CallError::new(error_type_of(&e), "could not read the reply"))?;
            body.extend_from_slice(&chunk);
            if body.len() > MAX_RESPONSE_BYTES {
                return Err(CallError::new("ResponseTooLarge", format!("more than {MAX_RESPONSE_BYTES} bytes")));
            }
        }
        if status != 200 {
            let hint = if status == 404 { " (is the model pulled?)" } else { "" };
            return Err(CallError::new("HTTPStatusError", format!("HTTP {status}{hint}")));
        }
        std::str::from_utf8(&body).ok().and_then(|s| serde_json::from_str::<Value>(s).ok()).ok_or_else(|| CallError::new("MalformedResponse", "response body is not JSON"))
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(r) => r,
        Err(_) => Err(CallError::new("TimeoutError", format!("no reply within {}s", timeout.as_secs_f64()))),
    }
}
