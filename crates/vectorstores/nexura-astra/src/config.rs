//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Keyspace used by new Astra serverless (vector) databases.
pub const DEFAULT_KEYSPACE: &str = "default_keyspace";

/// Where and how to reach the Astra DB Data API. The token is never shown by `Debug`.
#[derive(Clone)]
pub struct AstraConfig {
    /// API endpoint without trailing slash, e.g. `https://<db-id>-<region>.apps.astra.datastax.com`.
    pub endpoint: String,
    /// Application token, sent in the `Token` header.
    pub token: Option<String>,
    /// Keyspace holding the collections.
    pub keyspace: String,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// How many `findOneAndReplace` upserts run concurrently.
    pub concurrency: usize,
}

impl fmt::Debug for AstraConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AstraConfig")
            .field("endpoint", &self.endpoint)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("keyspace", &self.keyspace)
            .field("timeout", &self.timeout)
            .field("concurrency", &self.concurrency)
            .finish()
    }
}

impl AstraConfig {
    /// Config for `endpoint` (trailing slashes trimmed), default keyspace, no token.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            token: None,
            keyspace: DEFAULT_KEYSPACE.to_string(),
            timeout: None,
            concurrency: 8,
        }
    }

    /// Set the application token.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Set the keyspace.
    pub fn with_keyspace(mut self, keyspace: impl Into<String>) -> Self {
        self.keyspace = keyspace.into();
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Concurrent upserts (minimum 1).
    pub fn with_concurrency(mut self, n: usize) -> Self {
        self.concurrency = n.max(1);
        self
    }

    /// Read `ASTRA_DB_API_ENDPOINT` (required for use), `ASTRA_DB_APPLICATION_TOKEN` and
    /// `ASTRA_DB_KEYSPACE` (default `default_keyspace`). Returns `None` without an endpoint.
    pub fn from_env() -> Option<Self> {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self::new(get("ASTRA_DB_API_ENDPOINT")?);
        c.token = get("ASTRA_DB_APPLICATION_TOKEN");
        if let Some(k) = get("ASTRA_DB_KEYSPACE") {
            c.keyspace = k;
        }
        Some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_masking() {
        let c = AstraConfig::from_env_with(|k| match k {
            "ASTRA_DB_API_ENDPOINT" => Some("https://x.apps.astra.datastax.com/".into()),
            "ASTRA_DB_APPLICATION_TOKEN" => Some("AstraCS:sekrit".into()),
            "ASTRA_DB_KEYSPACE" => Some("ks".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.endpoint, "https://x.apps.astra.datastax.com");
        assert_eq!(c.keyspace, "ks");
        assert!(!format!("{c:?}").contains("sekrit"));
        assert!(AstraConfig::from_env_with(|_| None).is_none());
        assert_eq!(AstraConfig::new("e").keyspace, DEFAULT_KEYSPACE);
        assert_eq!(AstraConfig::new("e").with_concurrency(0).concurrency, 1);
    }
}
