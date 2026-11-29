//! Remote vector store backends behind [`VectorStoreComponent`](crate::vectorstores::VectorStoreComponent): Pinecone,
//! Weaviate, Milvus, Elasticsearch, OpenSearch, AstraDB, pgvector, Redis and MongoDB Atlas.
//!
//! Templates are always available so exported flows render, while each backend is built only when its cargo
//! feature is enabled. Every backend is a `nexura_core::VectorStore`, so ingest and search run through the same
//! `VectorStoreIndex` as the Qdrant component.


use nexura_core::DistanceMetric;
use weftra_core::{ComponentContext, ComponentError, ComponentTemplate, InputKind, InputSpec};
use serde_json::json;

use crate::options::BuiltinOptions;
use crate::util::*;
use crate::vectorstores::{Backend, StoreKind};

/// The embeddings input of a store (`embedding_model` for AstraDB, `embedding` elsewhere).
pub(crate) fn embedding_input(kind: StoreKind) -> &'static str {
    match kind {
        StoreKind::AstraDb => "embedding_model",
        _ => "embedding",
    }
}

/// The input naming the collection (namespace, index, table or class) of a remote store.
pub(crate) fn collection_input(kind: StoreKind) -> &'static str {
    match kind {
        StoreKind::Pinecone => "namespace",
        StoreKind::Weaviate | StoreKind::Elasticsearch | StoreKind::OpenSearch => "index_name",
        StoreKind::Redis => "redis_index_name",
        StoreKind::Valkey => "valkey_index_name",
        StoreKind::Cassandra | StoreKind::Supabase => "table_name",
        StoreKind::Hcd => "collection_name",
        StoreKind::Faiss => "index_name",
        StoreKind::Milvus | StoreKind::AstraDb | StoreKind::PgVector | StoreKind::MongoDbAtlas => "collection_name",
        StoreKind::Local | StoreKind::Chroma | StoreKind::Qdrant => "collection_name",
    }
}

/// Whether the component declares its own `search_type` / `number_of_results` (Langflow's option lists).
pub(crate) fn owns_search_inputs(kind: StoreKind) -> bool {
    matches!(kind, StoreKind::Elasticsearch | StoreKind::AstraDb | StoreKind::Cassandra | StoreKind::Faiss | StoreKind::Supabase | StoreKind::Hcd | StoreKind::Valkey)
}

/// Whether the `drop_old` input asks for the collection to be dropped before ingestion.
pub(crate) fn drops_old_collection(kind: StoreKind, ctx: &ComponentContext) -> Result<bool, ComponentError> {
    match kind {
        StoreKind::Milvus => bool_or(ctx, "drop_old", false),
        _ => Ok(false),
    }
}

/// Distance metric of a new collection, read from the component's metric input.
pub(crate) fn metric(kind: StoreKind, ctx: &ComponentContext) -> Result<DistanceMetric, ComponentError> {
    Ok(match kind {
        StoreKind::Pinecone => match opt(ctx, "distance_strategy")?.as_deref() {
            Some("Euclidean") => DistanceMetric::Euclidean,
            Some("Dot Product") => DistanceMetric::Dot,
            _ => DistanceMetric::Cosine,
        },
        StoreKind::Hcd => match opt(ctx, "metric")?.as_deref() {
            Some("euclidean") => DistanceMetric::Euclidean,
            Some("dot_product") => DistanceMetric::Dot,
            _ => DistanceMetric::Cosine,
        },
        StoreKind::MongoDbAtlas => match opt(ctx, "similarity")?.as_deref() {
            Some("euclidean") => DistanceMetric::Euclidean,
            Some("dotProduct") => DistanceMetric::Dot,
            _ => DistanceMetric::Cosine,
        },
        StoreKind::OpenSearch => match opt(ctx, "space_type")?.as_deref().unwrap_or("l2") {
            "l2" => DistanceMetric::Euclidean,
            "cosinesimil" => DistanceMetric::Cosine,
            "innerproduct" => DistanceMetric::Dot,
            other => return Err(ComponentError::build(format!("OpenSearch distance metric '{other}' is not supported (use l2, cosinesimil or innerproduct)"))),
        },
        _ => DistanceMetric::Cosine,
    })
}

/// Template of a remote store (its own inputs, then the embeddings handle). The shared ingest / search / output
/// inputs are added by the caller.
///
/// # Panics
/// Panics on the local stores (`Local`, `Chroma`, `Qdrant`), which are templated by `VectorStoreComponent`.
pub(crate) fn template(kind: StoreKind) -> ComponentTemplate {
    let t = match kind {
        StoreKind::Pinecone => ComponentTemplate::new("Pinecone", "Pinecone", "pinecone")
            .icon("Pinecone")
            .description("Pinecone Vector Store with search capabilities")
            .input(InputSpec::str("index_name", "Index Name").required())
            .input(InputSpec::str("namespace", "Namespace").info("Namespace for the index."))
            .input(InputSpec::dropdown("distance_strategy", "Distance Strategy", &["Cosine", "Euclidean", "Dot Product"]).value(json!("Cosine")).advanced())
            .input(InputSpec::secret("pinecone_api_key", "Pinecone API Key").required()),
        StoreKind::Weaviate => ComponentTemplate::new("Weaviate", "Weaviate", "weaviate")
            .icon("Weaviate")
            .description("Weaviate Vector Store with search capabilities")
            .input(InputSpec::str("url", "Weaviate URL").value(json!("http://localhost:8080")).required())
            .input(InputSpec::secret("api_key", "API Key"))
            .input(InputSpec::str("index_name", "Index Name").required()),
        StoreKind::Milvus => ComponentTemplate::new("Milvus", "Milvus", "milvus")
            .icon("Milvus")
            .description("Milvus vector store with search capabilities")
            .input(InputSpec::str("collection_name", "Collection Name").value(json!("langflow")))
            .input(InputSpec::str("uri", "Connection URI").value(json!("http://localhost:19530")))
            .input(InputSpec::secret("password", "Milvus Token"))
            .input(InputSpec::float("timeout", "Timeout").advanced())
            .input(InputSpec::bool("drop_old", "Drop Old Collection").value(json!(false)).advanced()),
        StoreKind::Elasticsearch => ComponentTemplate::new("Elasticsearch", "Elasticsearch", "elastic")
            .icon("Elasticsearch")
            .description("Elasticsearch Vector Store with advanced, customizable search capabilities.")
            .input(InputSpec::str("elasticsearch_url", "Elasticsearch URL").value(json!("http://localhost:9200")))
            .input(InputSpec::secret("cloud_id", "Elastic Cloud ID").info("Not supported by this build; use the Elasticsearch URL."))
            .input(InputSpec::str("index_name", "Index Name").value(json!("langflow")))
            .input(InputSpec::str("username", "Username"))
            .input(InputSpec::secret("password", "Elasticsearch Password"))
            .input(InputSpec::dropdown("search_type", "Search Type", &["similarity", "mmr"]).value(json!("similarity")).advanced())
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(4)).advanced().info("Number of results to return."))
            .input(InputSpec::secret("api_key", "Elastic API Key").advanced()),
        StoreKind::OpenSearch => ComponentTemplate::new("OpenSearchVectorStoreComponent", "OpenSearch", "elastic")
            .icon("OpenSearch")
            .description("Store and search documents using OpenSearch k-NN.")
            .input(InputSpec::str("opensearch_url", "OpenSearch URL").value(json!("http://localhost:9200")))
            .input(InputSpec::str("index_name", "Index Name").value(json!("langflow")))
            .input(InputSpec::dropdown("engine", "Vector Engine", &["lucene", "faiss"]).value(json!("lucene")).advanced())
            .input(InputSpec::dropdown("space_type", "Distance Metric", &["l2", "cosinesimil", "innerproduct"]).value(json!("l2")).advanced())
            .input(InputSpec::dropdown("auth_mode", "Authentication Mode", &["basic", "jwt"]).value(json!("basic")))
            .input(InputSpec::str("username", "Username").value(json!("admin")))
            .input(InputSpec::secret("password", "OpenSearch Password"))
            .input(InputSpec::secret("jwt_token", "JWT Token"))
            .input(InputSpec::int("request_timeout", "Request Timeout (seconds)").value(json!(60)).advanced()),
        StoreKind::AstraDb => ComponentTemplate::new("AstraDB", "Astra DB", "datastax")
            .icon("AstraDB")
            .description("Ingest and search documents in Astra DB")
            .input(InputSpec::secret("token", "Astra DB Application Token").required())
            .input(InputSpec::dropdown("environment", "Environment", &["prod", "test", "dev"]).value(json!("prod")).advanced())
            .input(InputSpec::str("api_endpoint", "Astra DB API Endpoint").required())
            .input(InputSpec::str("database_name", "Database").info("Accepted for parity; the API endpoint names the database."))
            .input(InputSpec::str("keyspace", "Keyspace").value(json!("default_keyspace")).advanced())
            .input(InputSpec::str("collection_name", "Collection").value(json!("langflow")))
            .input(InputSpec::bool("autodetect_collection", "Autodetect Collection").value(json!(true)).advanced().info("Accepted for parity; the collection's vector settings are always read from the database."))
            .input(InputSpec::new("embedding_model", "Embedding Model", InputKind::Model { model_type: "embedding".into() }).with_input_types(&["Embeddings"]).real_time_refresh().info("Specify the Embedding Model. Not required for Astra Vectorize collections (not supported here: pick a model or connect an Embeddings output)."))
            .input(InputSpec::secret("api_key", "API Key").advanced().info("Overrides global provider settings. Leave blank to use your pre-configured API Key."))
            .input(InputSpec::str("content_field", "Content Field").advanced().info("Accepted for parity; documents are stored with a `text` field."))
            .input(InputSpec::str("deletion_field", "Deletion Based On Field").advanced().info("When set, documents of the collection whose metadata value of this field matches the new documents' values are deleted before they are loaded."))
            .input(InputSpec::bool("ignore_invalid_documents", "Ignore Invalid Documents").advanced().info("Accepted for parity."))
            .input(InputSpec::new("astradb_vectorstore_kwargs", "AstraDBVectorStore Parameters", InputKind::NestedDict).advanced().info("Accepted for parity."))
            .input(InputSpec::dropdown("search_method", "Search Method", &["Hybrid Search", "Vector Search"]).value(json!("Vector Search")).advanced().real_time_refresh().info("Determine how your content is matched: Vector finds semantic similarity, and Hybrid Search (suggested) combines both approaches with a reranker. Hybrid search needs a collection with lexical and rerank enabled."))
            .input(InputSpec::dropdown("reranker", "Reranker", &[]).hidden().info("Post-retrieval model that re-scores results (the collection's reranking service is used)."))
            .input(InputSpec::new("lexical_terms", "Lexical Terms", InputKind::Query).with_input_types(&["Message"]).hidden().info("Add additional terms/keywords to augment search precision."))
            .input(InputSpec::int("number_of_results", "Number of Search Results").value(json!(4)).advanced())
            .input(InputSpec::dropdown("search_type", "Search Type", &["Similarity", "Similarity with score threshold", "MMR (Max Marginal Relevance)"]).value(json!("Similarity")).advanced())
            .input(InputSpec::float("search_score_threshold", "Search Score Threshold").value(json!(0)).advanced().info("Minimum similarity score (when using 'Similarity with score threshold')."))
            .input(InputSpec::new("advanced_search_filter", "Search Metadata Filter", InputKind::NestedDict).advanced().info("Optional dictionary of filters to apply to the search query.")),
        StoreKind::PgVector => ComponentTemplate::new("pgvector", "PGVector", "pgvector")
            .icon("cpu")
            .description("PGVector Vector Store with search capabilities")
            .input(InputSpec::secret("pg_server_url", "PostgreSQL Server Connection String").required())
            .input(InputSpec::str("collection_name", "Table").required()),
        StoreKind::Redis => ComponentTemplate::new("Redis", "Redis", "redis")
            .icon("Redis")
            .description("Implementation of Vector Store using Redis")
            .input(InputSpec::secret("redis_server_url", "Redis Server Connection String").required())
            .input(InputSpec::str("redis_index_name", "Redis Index")),
        StoreKind::MongoDbAtlas => ComponentTemplate::new("MongoDBAtlasVector", "MongoDB Atlas", "mongodb")
            .icon("MongoDB")
            .description("MongoDB Atlas Vector Store with search capabilities")
            .input(InputSpec::secret("mongodb_atlas_cluster_uri", "MongoDB Atlas Cluster URI").required())
            .input(InputSpec::str("db_name", "Database Name").required())
            .input(InputSpec::str("collection_name", "Collection Name").required())
            .input(InputSpec::dropdown("similarity", "Similarity", &["cosine", "euclidean", "dotProduct"]).value(json!("cosine")).advanced())
            .input(InputSpec::str("filter_field", "Filter Field").advanced().info("Comma-separated metadata fields declared as search filters when the collection is created.")),
        StoreKind::Cassandra => ComponentTemplate::new("Cassandra", "Cassandra", "datastax")
            .icon("Cassandra")
            .description("Cassandra Vector Store with search capabilities")
            .input(InputSpec::message_text("database_ref", "Contact Points / Astra Database ID").required().info("Contact points of the cluster, comma separated (host or host:port). An Astra database id needs the secure connect bundle, which is not supported here."))
            .input(InputSpec::message_text("username", "Username").info("Optional.").advanced())
            .input(InputSpec::secret("token", "Password / Astra DB Token").required().info("User password / Astra application token."))
            .input(InputSpec::message_text("keyspace", "Keyspace").required().info("Table Keyspace (database name)."))
            .input(InputSpec::message_text("table_name", "Table Name").required().info("The name of the table (or Astra collection) where vectors will be stored."))
            .input(InputSpec::int("ttl_seconds", "TTL Seconds").advanced().info("Optional time-to-live for the added texts (not supported by this build, ignored)."))
            .input(InputSpec::int("batch_size", "Batch Size").value(json!(16)).advanced().info("Optional number of records to process in a single batch."))
            .input(InputSpec::dropdown("setup_mode", "Setup Mode", &["Sync", "Async", "Off"]).value(json!("Sync")).advanced().info("Configuration mode for setting up the Cassandra table (the table is created on first use)."))
            .input(InputSpec::dict("cluster_kwargs", "Cluster arguments").advanced().info("Optional dictionary of additional keyword arguments for the Cassandra cluster (ignored)."))
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(4)).advanced().info("Number of results to return."))
            .input(InputSpec::dropdown("search_type", "Search Type", &["Similarity", "Similarity with score threshold", "MMR (Max Marginal Relevance)"]).value(json!("Similarity")).advanced().info("Search type to use"))
            .input(InputSpec::float("search_score_threshold", "Search Score Threshold").value(json!(0)).advanced().info("Minimum similarity score threshold for search results. (when using 'Similarity with score threshold')"))
            .input(InputSpec::dict("search_filter", "Search Metadata Filter").advanced().info("Optional dictionary of filters to apply to the search query."))
            .input(InputSpec::message_text("body_search", "Search Body").advanced().info("Document textual search terms to apply to the search query (not supported, ignored)."))
            .input(InputSpec::bool("enable_body_search", "Enable Body Search").advanced().info("Flag to enable body search (not supported, ignored).")),
        StoreKind::Supabase => ComponentTemplate::new("SupabaseVectorStore", "Supabase", "supabase")
            .icon("Supabase")
            .description("Supabase Vector Store with search capabilities")
            .input(InputSpec::str("supabase_url", "Supabase URL").required())
            .input(InputSpec::secret("supabase_service_key", "Supabase Service Key").required())
            .input(InputSpec::str("table_name", "Table Name").advanced().info("Table of the collection; the match function is `match_<table>` (see the nexura-supabase setup SQL)."))
            .input(InputSpec::str("query_name", "Query Name").advanced().info("Accepted for parity; the store calls `match_<table>`."))
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(4)).advanced().info("Number of results to return.")),
        StoreKind::Hcd => ComponentTemplate::new("HCD", "Hyper-Converged Database", "datastax")
            .icon("HCD")
            .description("Implementation of Vector Store using Hyper-Converged Database (HCD) with search capabilities")
            .input(InputSpec::str("collection_name", "Collection Name").required().info("The name of the collection within HCD where the vectors will be stored."))
            .input(InputSpec::str("username", "HCD Username").required().value(json!("hcd-superuser")).info("Authentication username for accessing HCD."))
            .input(InputSpec::secret("password", "HCD Password").required().info("Authentication password for accessing HCD."))
            .input(InputSpec::secret("api_endpoint", "HCD API Endpoint").required().info("API endpoint URL for the HCD service."))
            .input(InputSpec::str("namespace", "Namespace").value(json!("default_namespace")).advanced().info("Optional namespace within HCD to use for the collection."))
            .input(InputSpec::multiline("ca_certificate", "CA Certificate").advanced().info("Optional CA certificate for TLS connections to HCD (not supported, ignored)."))
            .input(InputSpec::dropdown("metric", "Metric", &["cosine", "dot_product", "euclidean"]).advanced().info("Optional distance metric for vector comparisons in the vector store."))
            .input(InputSpec::int("batch_size", "Batch Size").advanced().info("Optional number of data to process in a single batch."))
            .input(InputSpec::int("bulk_insert_batch_concurrency", "Bulk Insert Batch Concurrency").advanced())
            .input(InputSpec::int("bulk_insert_overwrite_concurrency", "Bulk Insert Overwrite Concurrency").advanced())
            .input(InputSpec::int("bulk_delete_concurrency", "Bulk Delete Concurrency").advanced())
            .input(InputSpec::dropdown("setup_mode", "Setup Mode", &["Sync", "Async", "Off"]).value(json!("Sync")).advanced().info("Configuration mode for setting up the vector store."))
            .input(InputSpec::bool("pre_delete_collection", "Pre Delete Collection").advanced().info("Boolean flag to determine whether to delete the collection before creating a new one."))
            .input(InputSpec::str("metadata_indexing_include", "Metadata Indexing Include").advanced())
            .input(InputSpec::str("metadata_indexing_exclude", "Metadata Indexing Exclude").advanced())
            .input(InputSpec::str("collection_indexing_policy", "Collection Indexing Policy").advanced())
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(4)).advanced().info("Number of results to return."))
            .input(InputSpec::dropdown("search_type", "Search Type", &["Similarity", "Similarity with score threshold", "MMR (Max Marginal Relevance)"]).value(json!("Similarity")).advanced())
            .input(InputSpec::float("search_score_threshold", "Search Score Threshold").value(json!(0)).advanced())
            .input(InputSpec::dict("search_filter", "Search Metadata Filter").list().advanced()),
        StoreKind::Valkey => ComponentTemplate::new("Valkey", "Valkey", "valkey")
            .icon("Valkey")
            .description("Implementation of Vector Store using Valkey (valkey-search)")
            .input(InputSpec::secret("valkey_server_url", "Valkey Server Connection String").required().info("Valkey server connection string."))
            .input(InputSpec::str("valkey_index_name", "Valkey Index").info("Name of the Valkey search index."))
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(4)).advanced().info("Number of results to return.")),
        StoreKind::Faiss => ComponentTemplate::new("FAISS", "FAISS", "faiss")
            .icon("FAISS")
            .description("FAISS Vector Store with search capabilities")
            .input(InputSpec::str("index_name", "Index Name").value(json!("langflow_index")))
            .input(InputSpec::str("persist_directory", "Persist Directory").info("Path to save the FAISS index. Here the index is persisted as JSON under this directory (not a binary FAISS index)."))
            .input(InputSpec::bool("allow_dangerous_deserialization", "Allow Dangerous Deserialization").value(json!(true)).advanced().info("Accepted for parity and ignored (JSON persistence)."))
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(4)).advanced().info("Number of results to return.")),
        StoreKind::Local | StoreKind::Chroma | StoreKind::Qdrant => unreachable!("local stores are templated by VectorStoreComponent"),
    };
    // AstraDB declares its own `embedding_model` picker (a ModelInput that also accepts an Embeddings connection)
    if kind == StoreKind::AstraDb {
        return t;
    }
    t.input(InputSpec::handle(embedding_input(kind), "Embedding", &["Embeddings"]))
}

#[allow(dead_code)]
fn not_compiled(label: &str, feature: &str) -> ComponentError {
    ComponentError::build(format!("{label} support is not compiled in (enable the `{feature}` feature)"))
}

/// A required text input, with a readable error when it is blank. (Used only by the enabled backends.)
#[allow(dead_code)]
pub(crate) fn required(ctx: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    opt(ctx, name)?.ok_or_else(|| ComponentError::build(format!("{label} is required")))
}

/// A required secret input. (Used only by the enabled backends.)
#[allow(dead_code)]
pub(crate) fn required_secret(ctx: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    secret_opt(ctx, name).ok_or_else(|| ComponentError::build(format!("{label} is required")))
}

/// Define a backend constructor that exists only with its cargo feature.
macro_rules! remote_backend {
    ($name:ident, $feature:literal, $label:literal, $opts:ident, $ctx:ident, $body:block) => {
        #[cfg(feature = $feature)]
        #[allow(unused_variables)]
        fn $name($opts: &BuiltinOptions, $ctx: &ComponentContext) -> Result<Backend, ComponentError> $body

        #[cfg(not(feature = $feature))]
        fn $name(_opts: &BuiltinOptions, _ctx: &ComponentContext) -> Result<Backend, ComponentError> {
            Err(not_compiled($label, $feature))
        }
    };
}

/// The store for a remote `kind`. Local stores are built by `VectorStoreComponent` and never reach this function.
pub(crate) fn backend(kind: StoreKind, opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Backend, ComponentError> {
    match kind {
        StoreKind::Pinecone => pinecone(opts, ctx),
        StoreKind::Weaviate => weaviate(opts, ctx),
        StoreKind::Milvus => milvus(opts, ctx),
        StoreKind::Elasticsearch => elasticsearch(opts, ctx),
        StoreKind::OpenSearch => opensearch(opts, ctx),
        StoreKind::AstraDb => astra(opts, ctx),
        StoreKind::PgVector => pgvector(opts, ctx),
        StoreKind::Redis => redis(opts, ctx),
        StoreKind::MongoDbAtlas => mongodb(opts, ctx),
        StoreKind::Cassandra => cassandra(opts, ctx),
        StoreKind::Supabase => supabase(opts, ctx),
        StoreKind::Hcd => hcd(opts, ctx),
        StoreKind::Valkey => valkey(opts, ctx),
        StoreKind::Faiss => unreachable!("FAISS is built by VectorStoreComponent (in-process store)"),
        StoreKind::Local | StoreKind::Chroma | StoreKind::Qdrant => unreachable!("local stores are built by VectorStoreComponent"),
    }
}

remote_backend!(pinecone, "pinecone", "Pinecone", opts, ctx, {
    use std::sync::Arc;
    use nexura_pinecone::{PineconeConfig, PineconeStore};
    let index = required(ctx, "index_name", "Index Name")?;
    let key = required_secret(ctx, "pinecone_api_key", "Pinecone API Key")?;
    // the data-plane host is looked up through the control plane from the index name
    let cfg = PineconeConfig::for_index(index).with_api_key(key);
    Ok((Arc::new(PineconeStore::with_transport(cfg, opts.transport_or_default())), None))
});

remote_backend!(weaviate, "weaviate", "Weaviate", opts, ctx, {
    use std::sync::Arc;
    use nexura_weaviate::{WeaviateConfig, WeaviateStore};
    let url = opt(ctx, "url")?.unwrap_or_else(|| "http://localhost:8080".to_owned());
    let mut cfg = WeaviateConfig::new(url);
    if let Some(k) = secret_opt(ctx, "api_key") {
        cfg = cfg.with_api_key(k);
    }
    Ok((Arc::new(WeaviateStore::with_transport(cfg, opts.transport_or_default())), None))
});

remote_backend!(milvus, "milvus", "Milvus", opts, ctx, {
    use std::sync::Arc;
    use nexura_milvus::{MilvusConfig, MilvusStore};
    use std::time::Duration;
    let uri = opt(ctx, "uri")?.unwrap_or_else(|| "http://localhost:19530".to_owned());
    let mut cfg = MilvusConfig::new(uri);
    if let Some(t) = secret_opt(ctx, "password") {
        cfg = cfg.with_token(t);
    }
    if let Some(s) = float_opt(ctx, "timeout")?.filter(|s| s.is_finite() && *s > 0.0) {
        cfg = cfg.with_timeout(Duration::from_secs_f64(s));
    }
    Ok((Arc::new(MilvusStore::with_transport(cfg, opts.transport_or_default())), None))
});

remote_backend!(elasticsearch, "elastic", "Elasticsearch", opts, ctx, {
    use std::sync::Arc;
    use nexura_elastic::{ElasticAuth, ElasticConfig, ElasticStore};
    if secret_opt(ctx, "cloud_id").is_some() {
        return Err(ComponentError::build("Elastic Cloud ID is not supported by this build; set the Elasticsearch URL instead"));
    }
    let url = opt(ctx, "elasticsearch_url")?.unwrap_or_else(|| "http://localhost:9200".to_owned());
    let auth = if let Some(k) = secret_opt(ctx, "api_key") {
        ElasticAuth::ApiKey(k)
    } else if let Some(username) = opt(ctx, "username")? {
        ElasticAuth::Basic { username, password: secret_opt(ctx, "password").unwrap_or_default() }
    } else {
        ElasticAuth::None
    };
    let cfg = ElasticConfig::elasticsearch(url).with_auth(auth);
    Ok((Arc::new(ElasticStore::with_transport(cfg, opts.transport_or_default())), None))
});

remote_backend!(opensearch, "elastic", "OpenSearch", opts, ctx, {
    use std::sync::Arc;
    use nexura_elastic::{ElasticAuth, ElasticConfig, ElasticStore, OpenSearchEngine};
    use std::time::Duration;
    let url = opt(ctx, "opensearch_url")?.unwrap_or_else(|| "http://localhost:9200".to_owned());
    let engine = match opt(ctx, "engine")?.as_deref().unwrap_or("lucene") {
        "lucene" => OpenSearchEngine::Lucene,
        "faiss" => OpenSearchEngine::Faiss,
        other => return Err(ComponentError::build(format!("OpenSearch vector engine '{other}' is not supported (use lucene or faiss)"))),
    };
    let auth = if opt(ctx, "auth_mode")?.as_deref() == Some("jwt") {
        ElasticAuth::Bearer(required_secret(ctx, "jwt_token", "JWT Token")?)
    } else {
        let username = opt(ctx, "username")?.unwrap_or_else(|| "admin".to_owned());
        ElasticAuth::Basic { username, password: secret_opt(ctx, "password").unwrap_or_default() }
    };
    let mut cfg = ElasticConfig::opensearch(url).with_engine(engine).with_auth(auth);
    if let Some(s) = int_opt(ctx, "request_timeout")?.filter(|s| *s > 0) {
        cfg = cfg.with_timeout(Duration::from_secs(s as u64));
    }
    Ok((Arc::new(ElasticStore::with_transport(cfg, opts.transport_or_default())), None))
});

remote_backend!(astra, "astra", "Astra DB", opts, ctx, {
    use std::sync::Arc;
    use nexura_astra::{AstraConfig, AstraStore};
    let endpoint = required(ctx, "api_endpoint", "Astra DB API Endpoint")?;
    let token = required_secret(ctx, "token", "Astra DB Application Token")?;
    let keyspace = opt(ctx, "keyspace")?.unwrap_or_else(|| "default_keyspace".to_owned());
    let cfg = AstraConfig::new(endpoint).with_token(token).with_keyspace(keyspace);
    Ok((Arc::new(AstraStore::with_transport(cfg, opts.transport_or_default())), None))
});

/// The pgvector configuration for a Postgres URL (the connection is opened lazily by the store).
#[cfg(feature = "pgvector")]
pub(crate) fn pgvector_config(url: &str) -> nexura_pgvector::PgVectorConfig {
    nexura_pgvector::PgVectorConfig::new(url)
}

remote_backend!(pgvector, "pgvector", "PGVector", opts, ctx, {
    use std::sync::Arc;
    use nexura_pgvector::PgVectorStore;
    let url = required_secret(ctx, "pg_server_url", "PostgreSQL Server Connection String")?;
    Ok((Arc::new(PgVectorStore::new(pgvector_config(&url))), None))
});

/// The Redis configuration for a connection URL (the connection is opened lazily by the store).
#[cfg(feature = "redis")]
pub(crate) fn redis_config(url: &str) -> nexura_redis::RedisConfig {
    nexura_redis::RedisConfig::new(url)
}

remote_backend!(redis, "redis", "Redis", opts, ctx, {
    use std::sync::Arc;
    use nexura_redis::RedisStore;
    let url = required_secret(ctx, "redis_server_url", "Redis Server Connection String")?;
    Ok((Arc::new(RedisStore::new(redis_config(&url))), None))
});

remote_backend!(cassandra, "cassandra", "Cassandra", opts, ctx, {
    use std::sync::Arc;
    use nexura_cassandra::{CassandraConfig, CassandraStore};
    let refs = required(ctx, "database_ref", "Contact Points")?;
    let uuid_like = refs.len() == 36 && refs.chars().filter(|c| *c == '-').count() == 4;
    if uuid_like {
        return Err(ComponentError::build("An Astra database id needs the secure connect bundle, which is not supported; give contact points (host:port) or use the AstraDB component"));
    }
    let points: Vec<String> = refs.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
    let keyspace = required(ctx, "keyspace", "Keyspace")?;
    let mut cfg = CassandraConfig::new(points).with_keyspace(keyspace);
    if let Some(p) = secret_opt(ctx, "token") {
        cfg = cfg.with_credentials(opt(ctx, "username")?.unwrap_or_else(|| "token".to_owned()), p);
    }
    Ok((Arc::new(CassandraStore::new(cfg)), None))
});

remote_backend!(supabase, "supabase", "Supabase", opts, ctx, {
    use std::sync::Arc;
    use nexura_supabase::{SupabaseConfig, SupabaseStore};
    let url = required(ctx, "supabase_url", "Supabase URL")?;
    let key = required_secret(ctx, "supabase_service_key", "Supabase Service Key")?;
    Ok((Arc::new(SupabaseStore::with_transport(SupabaseConfig::new(url, key), opts.transport_or_default())), None))
});

remote_backend!(hcd, "astra", "HCD", opts, ctx, {
    use std::sync::Arc;
    use base64::Engine;
    use nexura_astra::{AstraConfig, AstraStore};
    let endpoint = required_secret(ctx, "api_endpoint", "HCD API Endpoint")?;
    let user = required(ctx, "username", "HCD Username")?;
    let pass = required_secret(ctx, "password", "HCD Password")?;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    // the HCD Data API token is `Cassandra:<base64 user>:<base64 password>`
    let token = format!("Cassandra:{}:{}", b64(&user), b64(&pass));
    let keyspace = opt(ctx, "namespace")?.unwrap_or_else(|| "default_namespace".to_owned());
    let cfg = AstraConfig::new(endpoint).with_token(token).with_keyspace(keyspace);
    Ok((Arc::new(AstraStore::with_transport(cfg, opts.transport_or_default())), None))
});

remote_backend!(valkey, "redis", "Valkey", opts, ctx, {
    use std::sync::Arc;
    use nexura_redis::RedisStore;
    let url = required_secret(ctx, "valkey_server_url", "Valkey Server Connection String")?;
    Ok((Arc::new(RedisStore::new(redis_config(&url))), None))
});

/// Split a comma-separated list of metadata field names, dropping blanks. (Used only with the `mongodb` feature.)
#[allow(dead_code)]
pub(crate) fn split_fields(raw: &str) -> Vec<String> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// The MongoDB Atlas configuration (the client is created lazily by the store).
#[cfg(feature = "mongodb")]
pub(crate) fn mongodb_config(uri: &str, database: &str, filter_fields: Vec<String>) -> nexura_mongodb::MongoDbConfig {
    nexura_mongodb::MongoDbConfig::new(uri).with_database(database).with_filter_fields(filter_fields)
}

remote_backend!(mongodb, "mongodb", "MongoDB Atlas", opts, ctx, {
    use std::sync::Arc;
    use nexura_mongodb::MongoDbStore;
    let uri = required_secret(ctx, "mongodb_atlas_cluster_uri", "MongoDB Atlas Cluster URI")?;
    let db = required(ctx, "db_name", "Database Name")?;
    let fields = opt(ctx, "filter_field")?.map(|f| split_fields(&f)).unwrap_or_default();
    Ok((Arc::new(MongoDbStore::new(mongodb_config(&uri, &db, fields))), None))
});

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use weftra_core::FlowValue;

    fn ctx(pairs: &[(&str, &str)]) -> ComponentContext {
        let inputs: IndexMap<String, FlowValue> = pairs.iter().map(|(k, v)| ((*k).to_owned(), FlowValue::Text((*v).to_owned()))).collect();
        ComponentContext::standalone("VectorStore-1", inputs)
    }

    #[test]
    fn metric_mapping_per_backend() {
        assert_eq!(metric(StoreKind::Pinecone, &ctx(&[("distance_strategy", "Dot Product")])).unwrap(), DistanceMetric::Dot);
        assert_eq!(metric(StoreKind::Pinecone, &ctx(&[])).unwrap(), DistanceMetric::Cosine);
        assert_eq!(metric(StoreKind::MongoDbAtlas, &ctx(&[("similarity", "euclidean")])).unwrap(), DistanceMetric::Euclidean);
        assert_eq!(metric(StoreKind::MongoDbAtlas, &ctx(&[("similarity", "dotProduct")])).unwrap(), DistanceMetric::Dot);
        assert_eq!(metric(StoreKind::OpenSearch, &ctx(&[("space_type", "l2")])).unwrap(), DistanceMetric::Euclidean);
        assert_eq!(metric(StoreKind::OpenSearch, &ctx(&[("space_type", "cosinesimil")])).unwrap(), DistanceMetric::Cosine);
        assert_eq!(metric(StoreKind::OpenSearch, &ctx(&[("space_type", "innerproduct")])).unwrap(), DistanceMetric::Dot);
        let e = metric(StoreKind::OpenSearch, &ctx(&[("space_type", "linf")])).unwrap_err().to_string();
        assert!(e.contains("linf"), "{e}");
    }

    #[test]
    fn collection_and_embedding_inputs_follow_langflow_names() {
        assert_eq!(collection_input(StoreKind::Pinecone), "namespace");
        assert_eq!(collection_input(StoreKind::Redis), "redis_index_name");
        assert_eq!(collection_input(StoreKind::Weaviate), "index_name");
        assert_eq!(collection_input(StoreKind::MongoDbAtlas), "collection_name");
        assert_eq!(embedding_input(StoreKind::AstraDb), "embedding_model");
        assert_eq!(embedding_input(StoreKind::Milvus), "embedding");
        assert!(owns_search_inputs(StoreKind::Elasticsearch) && owns_search_inputs(StoreKind::AstraDb));
        assert!(!owns_search_inputs(StoreKind::Pinecone));
    }

    #[test]
    fn drop_old_only_for_milvus() {
        assert!(drops_old_collection(StoreKind::Milvus, &ctx(&[("drop_old", "true")])).unwrap());
        assert!(!drops_old_collection(StoreKind::Pinecone, &ctx(&[("drop_old", "true")])).unwrap());
    }

    #[test]
    fn split_fields_trims_and_drops_blanks() {
        assert_eq!(split_fields(" lang , year,, "), ["lang", "year"]);
        assert!(split_fields(" , ").is_empty());
    }

    #[cfg(feature = "pgvector")]
    #[test]
    fn pgvector_builder_keeps_the_url_and_defaults() {
        let cfg = pgvector_config("postgres://user:pw@localhost:5432/db");
        assert_eq!(cfg.url, "postgres://user:pw@localhost:5432/db");
        let store = nexura_pgvector::PgVectorStore::new(cfg);
        assert_eq!(store.config().url, "postgres://user:pw@localhost:5432/db");
    }

    #[cfg(feature = "redis")]
    #[test]
    fn redis_builder_keeps_the_url_and_is_lazy() {
        let cfg = redis_config("redis://127.0.0.1:6379");
        assert_eq!(cfg.url, "redis://127.0.0.1:6379");
        let store = nexura_redis::RedisStore::new(cfg);
        assert_eq!(store.config().url, "redis://127.0.0.1:6379");
    }

    #[cfg(feature = "mongodb")]
    #[test]
    fn mongodb_builder_sets_database_and_filter_fields() {
        let cfg = mongodb_config("mongodb+srv://u:p@cluster.example.net", "app", vec!["lang".into(), "year".into()]);
        assert_eq!(cfg.uri, "mongodb+srv://u:p@cluster.example.net");
        assert_eq!(cfg.database, "app");
        assert_eq!(cfg.filter_fields, ["lang", "year"]);
        let store = nexura_mongodb::MongoDbStore::new(cfg);
        assert_eq!(store.config().database, "app");
    }
}
