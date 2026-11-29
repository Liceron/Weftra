//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Default local Milvus REST endpoint.
pub const DEFAULT_MILVUS_URL: &str = "http://localhost:19530";

/// Where and how to reach Milvus / Zilliz. The token is never shown by `Debug`.
#[derive(Clone)]
pub struct MilvusConfig {
    /// Base URL without trailing slash.
    pub url: String,
    /// Sent as `Authorization: Bearer <token>` (Milvus: `user:password` or an API key; Zilliz: API key).
    pub token: Option<String>,
    /// Database name sent as `dbName`.
    pub db_name: String,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// Entities per upsert request.
    pub batch_size: usize,
}

impl fmt::Debug for MilvusConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MilvusConfig")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("db_name", &self.db_name)
            .field("timeout", &self.timeout)
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

impl Default for MilvusConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MILVUS_URL)
    }
}

impl MilvusConfig {
    /// Config for `url` (trailing slashes trimmed), database `default`, no token, 100-entity batches.
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into().trim_end_matches('/').to_string(), token: None, db_name: "default".into(), timeout: None, batch_size: 100 }
    }

    /// Set the bearer token.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Set the database name.
    pub fn with_db_name(mut self, db: impl Into<String>) -> Self {
        self.db_name = db.into();
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Entities per upsert request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Read `MILVUS_URL` (default `http://localhost:19530`), `MILVUS_TOKEN`, `MILVUS_DB_NAME` (default `default`).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self::new(get("MILVUS_URL").unwrap_or_else(|| DEFAULT_MILVUS_URL.to_string()));
        c.token = get("MILVUS_TOKEN");
        if let Some(db) = get("MILVUS_DB_NAME") {
            c.db_name = db;
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_masking() {
        let c = MilvusConfig::from_env_with(|k| match k {
            "MILVUS_URL" => Some("https://m.example.com:443/".into()),
            "MILVUS_TOKEN" => Some("root:sekrit".into()),
            "MILVUS_DB_NAME" => Some("prod".into()),
            _ => None,
        });
        assert_eq!((c.url.as_str(), c.db_name.as_str()), ("https://m.example.com:443", "prod"));
        assert!(!format!("{c:?}").contains("sekrit"));
        let d = MilvusConfig::from_env_with(|_| None);
        assert_eq!((d.url.as_str(), d.db_name.as_str()), (DEFAULT_MILVUS_URL, "default"));
        assert!(d.token.is_none());
        assert_eq!(MilvusConfig::default().with_batch_size(0).batch_size, 1);
    }
}
