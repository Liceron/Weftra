//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Default local Weaviate endpoint.
pub const DEFAULT_WEAVIATE_URL: &str = "http://localhost:8080";

/// Where and how to reach Weaviate. The API key is never shown by `Debug`.
#[derive(Clone)]
pub struct WeaviateConfig {
    /// Base URL without trailing slash.
    pub url: String,
    /// Sent as `Authorization: Bearer <key>` when present.
    pub api_key: Option<String>,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// Objects per `/v1/batch/objects` request.
    pub batch_size: usize,
}

impl fmt::Debug for WeaviateConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeaviateConfig")
            .field("url", &self.url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("timeout", &self.timeout)
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

impl Default for WeaviateConfig {
    fn default() -> Self {
        Self::new(DEFAULT_WEAVIATE_URL)
    }
}

impl WeaviateConfig {
    /// Config for `url` (trailing slashes trimmed), no auth, 100-object batches.
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into().trim_end_matches('/').to_string(), api_key: None, timeout: None, batch_size: 100 }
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

    /// Objects per batch request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Read `WEAVIATE_URL` (default `http://localhost:8080`) and `WEAVIATE_API_KEY` (optional).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self::new(get("WEAVIATE_URL").unwrap_or_else(|| DEFAULT_WEAVIATE_URL.to_string()));
        c.api_key = get("WEAVIATE_API_KEY");
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_masking() {
        let c = WeaviateConfig::from_env_with(|k| match k {
            "WEAVIATE_URL" => Some("https://w.example.com/".into()),
            "WEAVIATE_API_KEY" => Some("sekrit-key".into()),
            _ => None,
        });
        assert_eq!(c.url, "https://w.example.com");
        assert!(!format!("{c:?}").contains("sekrit-key"));
        let d = WeaviateConfig::from_env_with(|_| None);
        assert_eq!(d.url, DEFAULT_WEAVIATE_URL);
        assert!(d.api_key.is_none());
        assert_eq!(WeaviateConfig::default().with_batch_size(0).batch_size, 1);
    }
}
