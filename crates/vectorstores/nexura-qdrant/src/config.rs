//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Default local Qdrant REST endpoint.
pub const DEFAULT_QDRANT_URL: &str = "http://localhost:6333";

/// Where and how to reach Qdrant. The API key is never shown by `Debug`.
#[derive(Clone)]
pub struct QdrantConfig {
    /// Base URL without trailing slash, e.g. `http://localhost:6333`.
    pub url: String,
    /// Sent as the `api-key` header when present.
    pub api_key: Option<String>,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// Points per upsert request.
    pub batch_size: usize,
}

impl fmt::Debug for QdrantConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QdrantConfig")
            .field("url", &self.url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("timeout", &self.timeout)
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

impl Default for QdrantConfig {
    fn default() -> Self {
        Self::new(DEFAULT_QDRANT_URL)
    }
}

impl QdrantConfig {
    /// Config for `url` (trailing slashes are trimmed), no auth, 256-point batches.
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into().trim_end_matches('/').to_string(), api_key: None, timeout: None, batch_size: 256 }
    }

    /// Set the API key.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Points per upsert request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Read `QDRANT_URL` (default `http://localhost:6333`) and `QDRANT_API_KEY` (optional).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self::new(get("QDRANT_URL").unwrap_or_else(|| DEFAULT_QDRANT_URL.to_string()));
        c.api_key = get("QDRANT_API_KEY");
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_masking() {
        let c = QdrantConfig::from_env_with(|k| match k {
            "QDRANT_URL" => Some("https://q.example.com:6333/".into()),
            "QDRANT_API_KEY" => Some("sekrit-key".into()),
            _ => None,
        });
        assert_eq!(c.url, "https://q.example.com:6333");
        assert_eq!(c.api_key.as_deref(), Some("sekrit-key"));
        assert!(!format!("{c:?}").contains("sekrit-key"));
        let d = QdrantConfig::from_env_with(|_| None);
        assert_eq!(d.url, DEFAULT_QDRANT_URL);
        assert!(d.api_key.is_none());
        assert_eq!(QdrantConfig::default().with_batch_size(0).batch_size, 1);
    }
}
