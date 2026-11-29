//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Pinecone control-plane base URL.
pub const DEFAULT_CONTROL_URL: &str = "https://api.pinecone.io";
/// Value sent in the `X-Pinecone-Api-Version` header.
pub const DEFAULT_API_VERSION: &str = "2025-10";

/// Where and how to reach Pinecone. The API key is never shown by `Debug`.
#[derive(Clone)]
pub struct PineconeConfig {
    /// API key, sent as the `Api-Key` header.
    pub api_key: Option<String>,
    /// Data-plane host of the index, e.g. `https://my-index-abc123.svc.aped-1234.pinecone.io`.
    /// When unset, `index_name` is resolved through the control plane on first use.
    pub index_host: Option<String>,
    /// Index name (used to resolve the host and by the control-plane helpers).
    pub index_name: Option<String>,
    /// Control-plane base URL.
    pub control_url: String,
    /// `X-Pinecone-Api-Version` value.
    pub api_version: String,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// Vectors per upsert request (Pinecone allows at most 1000).
    pub batch_size: usize,
}

impl fmt::Debug for PineconeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PineconeConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("index_host", &self.index_host)
            .field("index_name", &self.index_name)
            .field("control_url", &self.control_url)
            .field("api_version", &self.api_version)
            .field("timeout", &self.timeout)
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

impl Default for PineconeConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            index_host: None,
            index_name: None,
            control_url: DEFAULT_CONTROL_URL.into(),
            api_version: DEFAULT_API_VERSION.into(),
            timeout: None,
            batch_size: 100,
        }
    }
}

fn normalize_host(h: &str) -> String {
    let h = h.trim().trim_end_matches('/');
    if h.starts_with("http://") || h.starts_with("https://") { h.to_string() } else { format!("https://{h}") }
}

impl PineconeConfig {
    /// Config for a known data-plane host (a bare host name gets `https://`).
    pub fn new(index_host: impl AsRef<str>) -> Self {
        Self { index_host: Some(normalize_host(index_host.as_ref())), ..Self::default() }
    }

    /// Config that resolves the host of `index_name` through the control plane.
    pub fn for_index(index_name: impl Into<String>) -> Self {
        Self { index_name: Some(index_name.into()), ..Self::default() }
    }

    /// Set the API key.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Set the index name.
    pub fn with_index_name(mut self, name: impl Into<String>) -> Self {
        self.index_name = Some(name.into());
        self
    }

    /// Override the control-plane URL.
    pub fn with_control_url(mut self, url: impl Into<String>) -> Self {
        self.control_url = url.into().trim_end_matches('/').to_string();
        self
    }

    /// Override the API version header.
    pub fn with_api_version(mut self, v: impl Into<String>) -> Self {
        self.api_version = v.into();
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Vectors per upsert request (clamped to 1..=1000).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.clamp(1, 1000);
        self
    }

    /// Read `PINECONE_API_KEY`, `PINECONE_INDEX_HOST`, `PINECONE_INDEX_NAME`, `PINECONE_CONTROL_URL`
    /// and `PINECONE_API_VERSION` (all optional here; a store needs a host or an index name).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self {
            api_key: get("PINECONE_API_KEY"),
            index_host: get("PINECONE_INDEX_HOST").map(|h| normalize_host(&h)),
            index_name: get("PINECONE_INDEX_NAME"),
            ..Self::default()
        };
        if let Some(u) = get("PINECONE_CONTROL_URL") {
            c.control_url = u.trim_end_matches('/').to_string();
        }
        if let Some(v) = get("PINECONE_API_VERSION") {
            c.api_version = v;
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_masking() {
        let c = PineconeConfig::from_env_with(|k| match k {
            "PINECONE_API_KEY" => Some("pc-sekrit".into()),
            "PINECONE_INDEX_HOST" => Some("idx-1.svc.pinecone.io/".into()),
            "PINECONE_INDEX_NAME" => Some("idx".into()),
            "PINECONE_API_VERSION" => Some("2025-04".into()),
            _ => None,
        });
        assert_eq!(c.index_host.as_deref(), Some("https://idx-1.svc.pinecone.io"));
        assert_eq!((c.index_name.as_deref(), c.api_version.as_str()), (Some("idx"), "2025-04"));
        assert!(!format!("{c:?}").contains("pc-sekrit"));
        let d = PineconeConfig::from_env_with(|_| None);
        assert!(d.api_key.is_none() && d.index_host.is_none());
        assert_eq!(d.control_url, DEFAULT_CONTROL_URL);
        assert_eq!(PineconeConfig::new("http://localhost:5080/").index_host.as_deref(), Some("http://localhost:5080"));
        assert_eq!(PineconeConfig::default().with_batch_size(5000).batch_size, 1000);
    }
}
