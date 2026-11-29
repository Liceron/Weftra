//! Connection and schema configuration.

use std::fmt;

/// Optional approximate-nearest-neighbour index created by `ensure_collection`.
///
/// Nexura's Python implementation creates no ANN index (exact sequential scan); this is an
/// opt-in addition. Syntax: <https://github.com/pgvector/pgvector#indexing>.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexKind {
    /// No ANN index: exact search by sequential scan (default, matches Nexura Python).
    #[default]
    None,
    /// `CREATE INDEX ... USING hnsw (embedding vector_*_ops) WITH (m = .., ef_construction = ..)`.
    /// pgvector limits HNSW to 2000 dimensions.
    Hnsw {
        /// Max connections per layer (pgvector default 16).
        m: u32,
        /// Candidate list size while building (pgvector default 64).
        ef_construction: u32,
    },
    /// `CREATE INDEX ... USING ivfflat (embedding vector_*_ops) WITH (lists = ..)`.
    /// Build it on a populated table for good recall.
    IvfFlat {
        /// Number of inverted lists.
        lists: u32,
    },
}

impl IndexKind {
    /// HNSW with pgvector's defaults (`m = 16`, `ef_construction = 64`).
    pub fn hnsw() -> Self {
        IndexKind::Hnsw { m: 16, ef_construction: 64 }
    }
}

/// Where and how to reach PostgreSQL. The URL (which may embed a password) is masked by `Debug`.
#[derive(Clone)]
pub struct PgVectorConfig {
    /// `postgres://user:password@host:port/db` connection URL.
    pub url: String,
    /// Maximum pool connections.
    pub max_connections: u32,
    /// Prefix of per-collection tables (sanitized to `[a-z0-9_]`).
    pub table_prefix: String,
    /// Name of the collection registry table (sanitized to `[a-z0-9_]`).
    pub registry_table: String,
    /// ANN index created together with each new collection table.
    pub index: IndexKind,
    /// Rows per multi-row `INSERT` (bounded so the bind-parameter limit is never reached).
    pub batch_size: usize,
}

/// Default connection URL for a local server.
pub const DEFAULT_PG_URL: &str = "postgres://postgres:postgres@localhost:5432/postgres";

impl fmt::Debug for PgVectorConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgVectorConfig")
            .field("url", &mask_url(&self.url))
            .field("max_connections", &self.max_connections)
            .field("table_prefix", &self.table_prefix)
            .field("registry_table", &self.registry_table)
            .field("index", &self.index)
            .field("batch_size", &self.batch_size)
            .finish()
    }
}

/// Replace the password of a `scheme://user:password@host` URL by `***`.
pub(crate) fn mask_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else { return url.to_string() };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else { return url.to_string() };
    let userinfo = &authority[..at];
    let Some(colon) = userinfo.find(':') else { return url.to_string() };
    format!("{}://{}:***{}", &url[..scheme_end], &userinfo[..colon], &rest[at..])
}

/// Lowercase and keep `[a-z0-9_]`; everything else becomes `_`.
pub(crate) fn sanitize_ident(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

impl Default for PgVectorConfig {
    fn default() -> Self {
        Self::new(DEFAULT_PG_URL)
    }
}

impl PgVectorConfig {
    /// Config for `url` with 5 connections, prefix `nx_vec_`, registry `nexura_vector_collections`,
    /// no ANN index and 200-row insert batches.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            max_connections: 5,
            table_prefix: "nx_vec_".into(),
            registry_table: "nexura_vector_collections".into(),
            index: IndexKind::None,
            batch_size: 200,
        }
    }

    /// Set the pool size (minimum 1).
    pub fn with_max_connections(mut self, n: u32) -> Self {
        self.max_connections = n.max(1);
        self
    }

    /// Set the table prefix (sanitized; never empty).
    pub fn with_table_prefix(mut self, p: impl AsRef<str>) -> Self {
        let s = sanitize_ident(p.as_ref());
        self.table_prefix = if s.is_empty() { "nx_vec_".into() } else { s };
        self
    }

    /// Set the registry table name (sanitized; never empty).
    pub fn with_registry_table(mut self, t: impl AsRef<str>) -> Self {
        let s = sanitize_ident(t.as_ref());
        self.registry_table = if s.is_empty() { "nexura_vector_collections".into() } else { s };
        self
    }

    /// Choose the ANN index created for new collections.
    pub fn with_index(mut self, index: IndexKind) -> Self {
        self.index = index;
        self
    }

    /// Rows per multi-row insert (1..=1000).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.clamp(1, 1000);
        self
    }

    /// Read `PGVECTOR_URL` (falling back to `DATABASE_URL`, then [`DEFAULT_PG_URL`]).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Self::new(get("PGVECTOR_URL").or_else(|| get("DATABASE_URL")).unwrap_or_else(|| DEFAULT_PG_URL.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_password() {
        let c = PgVectorConfig::new("postgres://alice:s3cret@db.example.com:5432/app?sslmode=require");
        let d = format!("{c:?}");
        assert!(!d.contains("s3cret"), "{d}");
        assert!(d.contains("alice:***@db.example.com:5432/app"), "{d}");
        assert_eq!(mask_url("postgres://host/db"), "postgres://host/db");
        assert_eq!(mask_url("postgres://user@host/db"), "postgres://user@host/db");
        assert_eq!(mask_url("postgres://u:p@h"), "postgres://u:***@h");
    }

    #[test]
    fn env_precedence() {
        let c = PgVectorConfig::from_env_with(|k| match k {
            "PGVECTOR_URL" => Some(" postgres://a@b/c ".into()),
            "DATABASE_URL" => Some("postgres://other".into()),
            _ => None,
        });
        assert_eq!(c.url, "postgres://a@b/c");
        let c = PgVectorConfig::from_env_with(|k| (k == "DATABASE_URL").then(|| "postgres://d@e/f".into()));
        assert_eq!(c.url, "postgres://d@e/f");
        assert_eq!(PgVectorConfig::from_env_with(|_| None).url, DEFAULT_PG_URL);
    }

    #[test]
    fn builders_sanitize() {
        let c = PgVectorConfig::default().with_table_prefix("My-Prefix;DROP ").with_registry_table("").with_batch_size(0).with_max_connections(0);
        assert_eq!(c.table_prefix, "my_prefix_drop_");
        assert_eq!(c.registry_table, "nexura_vector_collections");
        assert_eq!((c.batch_size, c.max_connections), (1, 1));
        assert_eq!(PgVectorConfig::default().with_batch_size(10_000).batch_size, 1000);
        assert_eq!(IndexKind::hnsw(), IndexKind::Hnsw { m: 16, ef_construction: 64 });
    }
}
