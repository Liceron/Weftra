//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Default local URI (note: Atlas Vector Search needs Atlas or an Atlas local deployment).
pub const DEFAULT_MONGODB_URI: &str = "mongodb://localhost:27017/?directConnection=true";

/// Where and how to reach MongoDB. Credentials in the URI are masked by `Debug`.
#[derive(Clone)]
pub struct MongoDbConfig {
    /// Connection string (`mongodb://` or `mongodb+srv://`).
    pub uri: String,
    /// Database holding the collections and the registry.
    pub database: String,
    /// Metadata fields (`"lang"`, `"meta.score"`) declared as `filter` fields in each new
    /// collection's vector search index. Atlas only allows `$vectorSearch` pre-filters on
    /// indexed fields, so search filters on other fields are rejected with a validation error.
    pub filter_fields: Vec<String>,
    /// Use exact (ENN) search instead of approximate (HNSW) search.
    pub exact: bool,
    /// `numCandidates = top_k * multiplier` (clamped to `top_k..=10000`; Atlas suggests 10-20x).
    pub candidates_multiplier: usize,
    /// Whether the `euclidean` score is `1 / (1 + d^2)` (Lucene, the default) rather than `1 / (1 + d)`.
    pub euclidean_score_squared: bool,
    /// How long `ensure_collection` waits for a new search index to become queryable.
    pub index_ready_timeout: Duration,
    /// Pause after writes so the asynchronously updated search index catches up (Atlas Vector
    /// Search is eventually consistent). `None` = do not wait.
    pub settle_delay: Option<Duration>,
    /// Prefix of per-collection MongoDB collection names.
    pub collection_prefix: String,
    /// Registry collection storing dimensions and metric per collection.
    pub registry_collection: String,
}

impl fmt::Debug for MongoDbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MongoDbConfig")
            .field("uri", &mask_uri(&self.uri))
            .field("database", &self.database)
            .field("filter_fields", &self.filter_fields)
            .field("exact", &self.exact)
            .field("candidates_multiplier", &self.candidates_multiplier)
            .field("euclidean_score_squared", &self.euclidean_score_squared)
            .field("index_ready_timeout", &self.index_ready_timeout)
            .field("settle_delay", &self.settle_delay)
            .finish()
    }
}

/// Replace `user:password@` credentials in a connection string by `user:***@`.
pub(crate) fn mask_uri(uri: &str) -> String {
    let Some(scheme_end) = uri.find("://") else { return uri.to_string() };
    let rest = &uri[scheme_end + 3..];
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else { return uri.to_string() };
    let userinfo = &authority[..at];
    match userinfo.find(':') {
        Some(c) => format!("{}://{}:***{}", &uri[..scheme_end], &userinfo[..c], &rest[at..]),
        None => format!("{}://***{}", &uri[..scheme_end], &rest[at..]),
    }
}

impl Default for MongoDbConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MONGODB_URI)
    }
}

impl MongoDbConfig {
    /// Config for `uri`, database `nexura`, approximate search, 20x candidates.
    pub fn new(uri: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            database: "nexura".into(),
            filter_fields: Vec::new(),
            exact: false,
            candidates_multiplier: 20,
            euclidean_score_squared: true,
            index_ready_timeout: Duration::from_secs(120),
            settle_delay: None,
            collection_prefix: "nx_".into(),
            registry_collection: "nexura_vector_collections".into(),
        }
    }

    /// Set the database name.
    pub fn with_database(mut self, db: impl Into<String>) -> Self {
        self.database = db.into();
        self
    }

    /// Declare metadata filter fields for new search indexes.
    pub fn with_filter_fields<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.filter_fields = fields.into_iter().map(Into::into).collect();
        self
    }

    /// Use exact (ENN) search.
    pub fn with_exact(mut self, exact: bool) -> Self {
        self.exact = exact;
        self
    }

    /// Set the candidates multiplier (minimum 1).
    pub fn with_candidates_multiplier(mut self, m: usize) -> Self {
        self.candidates_multiplier = m.max(1);
        self
    }

    /// Declare whether euclidean scores use the squared distance.
    pub fn with_euclidean_score_squared(mut self, v: bool) -> Self {
        self.euclidean_score_squared = v;
        self
    }

    /// Set the index readiness timeout.
    pub fn with_index_ready_timeout(mut self, t: Duration) -> Self {
        self.index_ready_timeout = t;
        self
    }

    /// Pause this long after writes (see [`settle_delay`](Self::settle_delay)).
    pub fn with_settle_delay(mut self, d: Duration) -> Self {
        self.settle_delay = Some(d);
        self
    }

    /// Read `MONGODB_URI` (default local) and `MONGODB_DATABASE` (default `nexura`).
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut c = Self::new(get("MONGODB_URI").unwrap_or_else(|| DEFAULT_MONGODB_URI.to_string()));
        if let Some(db) = get("MONGODB_DATABASE") {
            c.database = db;
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_credentials() {
        let c = MongoDbConfig::new("mongodb+srv://alice:s3cret@cluster0.example.mongodb.net/?retryWrites=true");
        let d = format!("{c:?}");
        assert!(!d.contains("s3cret"), "{d}");
        assert!(d.contains("alice:***@cluster0.example.mongodb.net"), "{d}");
        assert_eq!(mask_uri("mongodb://localhost:27017"), "mongodb://localhost:27017");
        assert_eq!(mask_uri("mongodb://tok@h/db"), "mongodb://***@h/db");
    }

    #[test]
    fn env_and_builders() {
        let c = MongoDbConfig::from_env_with(|k| match k {
            "MONGODB_URI" => Some(" mongodb://h ".into()),
            "MONGODB_DATABASE" => Some("prod".into()),
            _ => None,
        });
        assert_eq!((c.uri.as_str(), c.database.as_str()), ("mongodb://h", "prod"));
        let d = MongoDbConfig::from_env_with(|_| None);
        assert_eq!((d.uri.as_str(), d.database.as_str()), (DEFAULT_MONGODB_URI, "nexura"));
        let c = MongoDbConfig::default().with_filter_fields(["a", "b.c"]).with_exact(true).with_candidates_multiplier(0).with_settle_delay(Duration::from_secs(1));
        assert_eq!(c.filter_fields, vec!["a".to_string(), "b.c".to_string()]);
        assert!(c.exact);
        assert_eq!(c.candidates_multiplier, 1);
        assert_eq!(c.settle_delay, Some(Duration::from_secs(1)));
    }
}
