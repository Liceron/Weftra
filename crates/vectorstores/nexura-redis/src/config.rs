//! Connection configuration.

use std::fmt;

/// Vector index algorithm (<https://redis.io/docs/latest/develop/ai/search-and-query/vectors/>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VectorAlgorithm {
    /// Exact brute-force search (default: results are exact, suited to < 1M vectors).
    #[default]
    Flat,
    /// Approximate HNSW graph.
    Hnsw {
        /// `M`, max outgoing edges per node (Redis default 16).
        m: u32,
        /// `EF_CONSTRUCTION` (Redis default 200).
        ef_construction: u32,
        /// `EF_RUNTIME`, sent with every query (Redis default 10).
        ef_runtime: u32,
    },
}

impl VectorAlgorithm {
    /// HNSW with Redis' defaults for `M`/`EF_CONSTRUCTION` and `EF_RUNTIME = 100`.
    pub fn hnsw() -> Self {
        VectorAlgorithm::Hnsw { m: 16, ef_construction: 200, ef_runtime: 100 }
    }
}

/// Default local Redis URL.
pub const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// Where and how to reach Redis. The URL (it may carry a password) is masked by `Debug`.
#[derive(Clone)]
pub struct RedisConfig {
    /// `redis://[user:password@]host:port[/db]` (or `rediss://`).
    pub url: String,
    /// Vector index algorithm for new collections.
    pub algorithm: VectorAlgorithm,
    /// Whether the server reports `L2` distance squared (Redis' vector library returns the
    /// squared distance in practice although the docs print the square-root formula).
    /// Default `true`; set `false` if a live check shows plain Euclidean distance.
    pub l2_is_squared: bool,
}

impl fmt::Debug for RedisConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisConfig")
            .field("url", &mask_url(&self.url))
            .field("algorithm", &self.algorithm)
            .field("l2_is_squared", &self.l2_is_squared)
            .finish()
    }
}

/// Replace the password of `scheme://user:password@host` by `***`.
pub(crate) fn mask_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else { return url.to_string() };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else { return url.to_string() };
    let userinfo = &authority[..at];
    match userinfo.find(':') {
        Some(colon) => format!("{}://{}:***{}", &url[..scheme_end], &userinfo[..colon], &rest[at..]),
        None => format!("{}://***{}", &url[..scheme_end], &rest[at..]),
    }
}

impl Default for RedisConfig {
    fn default() -> Self {
        Self::new(DEFAULT_REDIS_URL)
    }
}

impl RedisConfig {
    /// Config for `url` with a FLAT index.
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), algorithm: VectorAlgorithm::Flat, l2_is_squared: true }
    }

    /// Choose the index algorithm.
    pub fn with_algorithm(mut self, a: VectorAlgorithm) -> Self {
        self.algorithm = a;
        self
    }

    /// Declare whether `L2` distances come back squared.
    pub fn with_l2_is_squared(mut self, v: bool) -> Self {
        self.l2_is_squared = v;
        self
    }

    /// Read `REDIS_URL` (default `redis://127.0.0.1:6379`).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let url = lookup("REDIS_URL").map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_REDIS_URL.to_string());
        Self::new(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_and_env() {
        let c = RedisConfig::new("redis://default:hunter2@cache.example.com:6379/0");
        let d = format!("{c:?}");
        assert!(!d.contains("hunter2"), "{d}");
        assert!(d.contains("default:***@cache.example.com"), "{d}");
        assert_eq!(mask_url("redis://:pw@h"), "redis://:***@h");
        assert_eq!(mask_url("redis://tokenonly@h"), "redis://***@h");
        assert_eq!(mask_url("redis://h:6379"), "redis://h:6379");
        assert_eq!(RedisConfig::from_env_with(|_| None).url, DEFAULT_REDIS_URL);
        assert_eq!(RedisConfig::from_env_with(|_| Some(" redis://x ".into())).url, "redis://x");
        let c = RedisConfig::default().with_algorithm(VectorAlgorithm::hnsw()).with_l2_is_squared(false);
        assert_eq!(c.algorithm, VectorAlgorithm::Hnsw { m: 16, ef_construction: 200, ef_runtime: 100 });
        assert!(!c.l2_is_squared);
    }
}
