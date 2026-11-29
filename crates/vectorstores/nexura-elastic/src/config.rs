//! Connection configuration.

use std::fmt;
use std::time::Duration;

use base64::Engine as _;

/// Which search engine the cluster runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Elasticsearch 8.11+ (`dense_vector`, `max_inner_product` similarity).
    Elasticsearch,
    /// OpenSearch with the k-NN plugin (`knn_vector`, `index.knn`).
    OpenSearch,
}

/// k-NN engine used for OpenSearch indices (ignored for Elasticsearch).
///
/// `Lucene` (default) supports `l2`, `cosinesimil` and `innerproduct` with efficient filtering
/// inside the `knn` clause; `Faiss` is also supported. The legacy `nmslib` engine is not offered:
/// it cannot apply filters inside the k-NN search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenSearchEngine {
    /// Lucene HNSW.
    #[default]
    Lucene,
    /// Faiss HNSW.
    Faiss,
}

impl OpenSearchEngine {
    pub(crate) fn name(self) -> &'static str {
        match self {
            OpenSearchEngine::Lucene => "lucene",
            OpenSearchEngine::Faiss => "faiss",
        }
    }
}

/// Credentials. Secrets are never shown by `Debug`.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum ElasticAuth {
    /// No `Authorization` header.
    #[default]
    None,
    /// `Authorization: Basic base64(user:password)`.
    Basic {
        /// User name.
        username: String,
        /// Password.
        password: String,
    },
    /// `Authorization: Bearer <token>` (service tokens / JWT; the Nexura Python adapters send this
    /// for OpenSearch, which is also what OpenSearch security accepts for JWT/OIDC setups).
    Bearer(String),
    /// `Authorization: ApiKey <base64(id:api_key)>` (Elasticsearch API keys).
    ApiKey(String),
}

impl fmt::Debug for ElasticAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ElasticAuth::None => f.write_str("None"),
            ElasticAuth::Basic { username, .. } => write!(f, "Basic {{ username: {username:?}, password: \"***\" }}"),
            ElasticAuth::Bearer(_) => f.write_str("Bearer(\"***\")"),
            ElasticAuth::ApiKey(_) => f.write_str("ApiKey(\"***\")"),
        }
    }
}

impl ElasticAuth {
    /// Value of the `Authorization` header.
    pub(crate) fn header(&self) -> Option<String> {
        match self {
            ElasticAuth::None => None,
            ElasticAuth::Basic { username, password } => {
                Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))))
            }
            ElasticAuth::Bearer(t) => Some(format!("Bearer {t}")),
            ElasticAuth::ApiKey(k) => Some(format!("ApiKey {k}")),
        }
    }

    pub(crate) fn secrets(&self) -> Vec<String> {
        match self {
            ElasticAuth::None => vec![],
            ElasticAuth::Basic { password, .. } => {
                vec![password.clone(), self.header().unwrap_or_default().trim_start_matches("Basic ").to_string()]
            }
            ElasticAuth::Bearer(t) | ElasticAuth::ApiKey(t) => vec![t.clone()],
        }
    }

    /// API key from the `id` and `api_key` halves returned by `POST /_security/api_key`.
    pub fn api_key_pair(id: &str, api_key: &str) -> Self {
        ElasticAuth::ApiKey(base64::engine::general_purpose::STANDARD.encode(format!("{id}:{api_key}")))
    }
}

/// Where and how to reach the cluster.
#[derive(Debug, Clone)]
pub struct ElasticConfig {
    /// Base URL without trailing slash, e.g. `http://localhost:9200`.
    pub url: String,
    /// Engine dialect.
    pub dialect: Dialect,
    /// Credentials.
    pub auth: ElasticAuth,
    /// OpenSearch k-NN engine for new indices.
    pub engine: OpenSearchEngine,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// Documents per `_bulk` request.
    pub batch_size: usize,
}

impl ElasticConfig {
    /// Config for `url` and `dialect` with no auth and 200-document bulk batches.
    pub fn new(url: impl Into<String>, dialect: Dialect) -> Self {
        Self {
            url: url.into().trim_end_matches('/').to_string(),
            dialect,
            auth: ElasticAuth::None,
            engine: OpenSearchEngine::default(),
            timeout: None,
            batch_size: 200,
        }
    }

    /// Elasticsearch config for `url`.
    pub fn elasticsearch(url: impl Into<String>) -> Self {
        Self::new(url, Dialect::Elasticsearch)
    }

    /// OpenSearch config for `url`.
    pub fn opensearch(url: impl Into<String>) -> Self {
        Self::new(url, Dialect::OpenSearch)
    }

    /// Set the credentials.
    pub fn with_auth(mut self, auth: ElasticAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Set the OpenSearch k-NN engine.
    pub fn with_engine(mut self, engine: OpenSearchEngine) -> Self {
        self.engine = engine;
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Documents per `_bulk` request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Elasticsearch: `ELASTICSEARCH_URL` (default `http://localhost:9200`), then credentials from
    /// `ELASTICSEARCH_API_KEY` (base64 `id:key`), else `ELASTICSEARCH_USERNAME` + `ELASTICSEARCH_PASSWORD`.
    /// OpenSearch: `OPENSEARCH_URL`, then `OPENSEARCH_TOKEN` (Bearer), else `OPENSEARCH_USERNAME` + `OPENSEARCH_PASSWORD`.
    pub fn from_env(dialect: Dialect) -> Self {
        Self::from_env_with(dialect, |k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(dialect: Dialect, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (p, token_var) = match dialect {
            Dialect::Elasticsearch => ("ELASTICSEARCH", "ELASTICSEARCH_API_KEY"),
            Dialect::OpenSearch => ("OPENSEARCH", "OPENSEARCH_TOKEN"),
        };
        let mut c = Self::new(get(&format!("{p}_URL")).unwrap_or_else(|| "http://localhost:9200".into()), dialect);
        c.auth = if let Some(t) = get(token_var) {
            match dialect {
                Dialect::Elasticsearch => ElasticAuth::ApiKey(t),
                Dialect::OpenSearch => ElasticAuth::Bearer(t),
            }
        } else if let (Some(u), Some(pw)) = (get(&format!("{p}_USERNAME")), get(&format!("{p}_PASSWORD"))) {
            ElasticAuth::Basic { username: u, password: pw }
        } else {
            ElasticAuth::None
        };
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_per_dialect_and_masking() {
        let env = |k: &str| match k {
            "ELASTICSEARCH_URL" => Some("https://es:9200/".to_string()),
            "ELASTICSEARCH_API_KEY" => Some("abc==".into()),
            "OPENSEARCH_USERNAME" => Some("admin".into()),
            "OPENSEARCH_PASSWORD" => Some("sekrit-pw".into()),
            _ => None,
        };
        let es = ElasticConfig::from_env_with(Dialect::Elasticsearch, env);
        assert_eq!(es.url, "https://es:9200");
        assert_eq!(es.auth.header().unwrap(), "ApiKey abc==");
        let os = ElasticConfig::from_env_with(Dialect::OpenSearch, env);
        assert_eq!(os.url, "http://localhost:9200");
        assert_eq!(os.auth.header().unwrap(), "Basic YWRtaW46c2Vrcml0LXB3");
        assert!(!format!("{os:?}").contains("sekrit-pw"));
        assert!(!format!("{es:?}").contains("abc=="));
        let bearer = ElasticConfig::from_env_with(Dialect::OpenSearch, |k| (k == "OPENSEARCH_TOKEN").then(|| "tok".to_string()));
        assert_eq!(bearer.auth.header().unwrap(), "Bearer tok");
        assert!(ElasticConfig::from_env_with(Dialect::Elasticsearch, |_| None).auth.header().is_none());
        assert_eq!(ElasticAuth::api_key_pair("id", "key").header().unwrap(), "ApiKey aWQ6a2V5");
        assert_eq!(ElasticConfig::elasticsearch("e").with_batch_size(0).batch_size, 1);
    }
}
