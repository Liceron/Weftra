//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Default local Chroma server.
pub const DEFAULT_CHROMA_URL: &str = "http://localhost:8000";

/// How the token is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChromaAuth {
    /// `x-chroma-token: <key>` (Chroma Cloud and token-auth servers).
    #[default]
    XChromaToken,
    /// `Authorization: Bearer <key>`.
    Bearer,
}

/// Where and how to reach Chroma. The key is never shown by `Debug`.
#[derive(Clone)]
pub struct ChromaConfig {
    /// Base URL without trailing slash.
    pub url: String,
    /// Token, sent according to [`auth`](Self::auth).
    pub api_key: Option<String>,
    /// Header style.
    pub auth: ChromaAuth,
    /// Tenant (default `default_tenant`).
    pub tenant: String,
    /// Database (default `default_database`).
    pub database: String,
    /// Per-request timeout.
    pub timeout: Option<Duration>,
    /// Records per upsert request.
    pub batch_size: usize,
}

impl fmt::Debug for ChromaConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChromaConfig")
            .field("url", &self.url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("auth", &self.auth)
            .field("tenant", &self.tenant)
            .field("database", &self.database)
            .field("timeout", &self.timeout)
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

impl Default for ChromaConfig {
    fn default() -> Self {
        Self::new(DEFAULT_CHROMA_URL)
    }
}

impl ChromaConfig {
    /// Config for `url` with default tenant/database and no auth.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into().trim_end_matches('/').to_string(),
            api_key: None,
            auth: ChromaAuth::default(),
            tenant: "default_tenant".into(),
            database: "default_database".into(),
            timeout: None,
            batch_size: 100,
        }
    }

    /// Set the token.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Choose the auth header style.
    pub fn with_auth(mut self, auth: ChromaAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Set tenant and database.
    pub fn with_tenant_database(mut self, tenant: impl Into<String>, database: impl Into<String>) -> Self {
        self.tenant = tenant.into();
        self.database = database.into();
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Records per upsert request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Read `CHROMA_URL`, `CHROMA_API_KEY`, `CHROMA_TENANT`, `CHROMA_DATABASE`.
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self::new(get("CHROMA_URL").unwrap_or_else(|| DEFAULT_CHROMA_URL.to_string()));
        c.api_key = get("CHROMA_API_KEY");
        if let Some(t) = get("CHROMA_TENANT") {
            c.tenant = t;
        }
        if let Some(d) = get("CHROMA_DATABASE") {
            c.database = d;
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_defaults_and_masking() {
        let c = ChromaConfig::from_env_with(|k| match k {
            "CHROMA_URL" => Some("https://api.trychroma.com/".into()),
            "CHROMA_API_KEY" => Some("ck-secret".into()),
            "CHROMA_TENANT" => Some("t1".into()),
            "CHROMA_DATABASE" => Some("d1".into()),
            _ => None,
        });
        assert_eq!((c.url.as_str(), c.tenant.as_str(), c.database.as_str()), ("https://api.trychroma.com", "t1", "d1"));
        assert!(!format!("{c:?}").contains("ck-secret"));
        let d = ChromaConfig::from_env_with(|_| None);
        assert_eq!((d.url.as_str(), d.tenant.as_str(), d.database.as_str()), (DEFAULT_CHROMA_URL, "default_tenant", "default_database"));
        assert!(d.api_key.is_none());
    }
}
