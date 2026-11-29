//! Vector store components: `LocalDB`, `Chroma`, `QdrantVectorStoreComponent` and the remote backends of
//! [`crate::vectorstores_remote`] (Pinecone, Weaviate, Milvus, Elasticsearch, OpenSearch, AstraDB, pgvector, Redis,
//! MongoDB Atlas). All of them share one ingest / search / outputs shape.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{DistanceMetric, Document, EmbeddingModel, ExecutionContext, VectorStore};
use weftra_core::value::{Data, Retriever, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_vectorstores::{AddOptions, InMemoryVectorStore, VectorStoreIndex};
use serde_json::json;
use uuid::Uuid;

use crate::options::BuiltinOptions;
use crate::processing::documents_from;
use crate::util::*;
use crate::vectorstores_remote as remote;

/// Which backend a vector store component talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// In-process store, optionally persisted as JSON under `persist_directory` (`LocalDB`).
    Local,
    /// Chroma over HTTP; without a server host it behaves like [`StoreKind::Local`] (`Chroma`).
    Chroma,
    /// Qdrant over REST (`QdrantVectorStoreComponent`).
    Qdrant,
    /// Pinecone (`Pinecone`).
    Pinecone,
    /// Weaviate (`Weaviate`).
    Weaviate,
    /// Milvus / Zilliz (`Milvus`).
    Milvus,
    /// Elasticsearch (`Elasticsearch`).
    Elasticsearch,
    /// OpenSearch (`OpenSearchVectorStoreComponent`).
    OpenSearch,
    /// DataStax Astra DB (`AstraDB`).
    AstraDb,
    /// PostgreSQL with pgvector (`pgvector`).
    PgVector,
    /// Redis Stack / Redis 8 search (`Redis`).
    Redis,
    /// MongoDB Atlas Vector Search (`MongoDBAtlasVector`).
    MongoDbAtlas,
    /// Apache Cassandra / DataStax vector search over CQL (`Cassandra`).
    Cassandra,
    /// Supabase (PostgREST + pgvector) (`SupabaseVectorStore`).
    Supabase,
    /// DataStax Hyper-Converged Database through the Data API (`HCD`).
    Hcd,
    /// Valkey search (`Valkey`).
    Valkey,
    /// In-process store with JSON persistence standing in for FAISS (`FAISS`).
    Faiss,
}

/// A vector store component.
pub struct VectorStoreComponent {
    opts: BuiltinOptions,
    kind: StoreKind,
}

impl VectorStoreComponent {
    /// Create the component for `kind`.
    pub fn new(opts: BuiltinOptions, kind: StoreKind) -> Self {
        Self { opts, kind }
    }

    /// The input holding the embeddings handle (`embedding_model` for AstraDB, `embedding` elsewhere).
    fn embedding_input(&self) -> &'static str {
        match self.kind {
            StoreKind::AstraDb => "embedding_model",
            _ => "embedding",
        }
    }

    /// The input holding the collection (table / index / namespace) name.
    fn collection_input(&self) -> &'static str {
        match self.kind {
            StoreKind::Local | StoreKind::Chroma | StoreKind::Qdrant => "collection_name",
            kind => remote::collection_input(kind),
        }
    }

    /// Distance metric of a new collection.
    fn metric(&self, ctx: &ComponentContext) -> Result<DistanceMetric, ComponentError> {
        match self.kind {
            StoreKind::Pinecone | StoreKind::OpenSearch | StoreKind::MongoDbAtlas | StoreKind::Hcd => remote::metric(self.kind, ctx),
            _ => Ok(match opt(ctx, "distance_func")?.as_deref() {
                Some("Euclidean") => DistanceMetric::Euclidean,
                Some("Dot Product") => DistanceMetric::Dot,
                _ => DistanceMetric::Cosine,
            }),
        }
    }
}

struct IndexRetriever {
    index: Arc<VectorStoreIndex>,
    mmr: bool,
}

#[async_trait]
impl Retriever for IndexRetriever {
    async fn retrieve(&self, query: &str, k: usize) -> Result<Vec<Document>, ComponentError> {
        let ctx = ExecutionContext::new();
        let r = if self.mmr { self.index.max_marginal_relevance_search(query, k, (k * 4).max(20), 0.5, None, &ctx).await } else { self.index.similarity_search(query, k, None, &ctx).await };
        r.map_err(nx)
    }
}

fn common_inputs() -> Vec<InputSpec> {
    vec![
        InputSpec::handle("ingest_data", "Ingest Data", &["Data", "DataFrame", "Table"]).list(),
        InputSpec::new("search_query", "Search Query", InputKind::Query).with_input_types(&["Message"]).tool_mode().info("Enter a query to run a similarity search."),
        InputSpec::bool("should_cache_vector_store", "Cache Vector Store").value(json!(true)).advanced().info("If True, the vector store will be cached for the current build of the component."),
    ]
}

fn common_outputs() -> Vec<OutputDef> {
    vec![
        OutputDef::new("search_results", "Search Results", &["Data", "JSON"]).method("search_documents").info("Performs semantic similarity search in the vector store to find relevant documents."),
        OutputDef::new("dataframe", "Table", &["DataFrame", "Table"]).method("as_dataframe").no_tool(),
        OutputDef::new("vector_store", "Vector Store", &["VectorStore"]).method("build_vector_store").no_tool(),
        OutputDef::new("retriever", "Retriever", &["Retriever"]).method("build_retriever").no_tool(),
    ]
}

fn search_inputs(k_default: i64) -> Vec<InputSpec> {
    vec![
        InputSpec::dropdown("search_type", "Search Type", &["Similarity", "MMR"]).value(json!("Similarity")),
        InputSpec::int("number_of_results", "Number of Results").value(json!(k_default)).advanced().info("Number of results to return."),
        InputSpec::int("limit", "Limit").advanced().info("Limit the number of records to compare when Allow Duplicates is False."),
    ]
}

#[async_trait]
impl Component for VectorStoreComponent {
    fn template(&self) -> ComponentTemplate {
        let embedding = InputSpec::handle(self.embedding_input(), "Embedding", &["Embeddings"]);
        let dup = InputSpec::bool("allow_duplicates", "Allow Duplicates").advanced().info("If false, will not add documents that are already in the Vector Store.");
        let mut t = match self.kind {
            StoreKind::Local => ComponentTemplate::new("LocalDB", "Local DB", "chroma")
                .icon("Chroma")
                .description("Local in-process vector store with optional JSON persistence.")
                .input(InputSpec::new("mode", "Mode", InputKind::Tab { options: vec!["Ingest".into(), "Retrieve".into()] }).value(json!("Retrieve")))
                .input(InputSpec::str("collection_name", "Collection Name").value(json!("langflow")))
                .input(InputSpec::str("persist_directory", "Persist Directory").info("Directory where the collection is persisted as JSON. Empty keeps it in memory.").advanced())
                .input(embedding)
                .input(dup),
            StoreKind::Chroma => ComponentTemplate::new("Chroma", "Chroma DB", "chroma")
                .icon("Chroma")
                .description("Chroma Vector Store with search capabilities")
                .input(InputSpec::str("collection_name", "Collection Name").value(json!("langflow")))
                .input(InputSpec::str("persist_directory", "Persist Directory").info("Used when no server host is set: the collection is persisted as JSON in this directory."))
                .input(embedding)
                .input(InputSpec::str("chroma_server_host", "Server Host").advanced())
                .input(InputSpec::int("chroma_server_http_port", "Server HTTP Port").advanced())
                .input(InputSpec::int("chroma_server_grpc_port", "Server gRPC Port").advanced())
                .input(InputSpec::bool("chroma_server_ssl_enabled", "Server SSL Enabled").advanced())
                .input(dup),
            StoreKind::Qdrant => ComponentTemplate::new("QdrantVectorStoreComponent", "Qdrant", "qdrant")
                .icon("Qdrant")
                .description("Qdrant Vector Store with search capabilities")
                .input(InputSpec::str("collection_name", "Collection Name").required())
                .input(InputSpec::str("host", "Host").value(json!("localhost")).advanced())
                .input(InputSpec::int("port", "Port").value(json!(6333)).advanced())
                .input(InputSpec::int("grpc_port", "gRPC Port").value(json!(6334)).advanced())
                .input(InputSpec::secret("api_key", "Qdrant API Key").advanced())
                .input(InputSpec::str("prefix", "Prefix").advanced())
                .input(InputSpec::int("timeout", "Timeout").advanced())
                .input(InputSpec::str("path", "Path").advanced())
                .input(InputSpec::str("url", "URL").advanced())
                .input(InputSpec::dropdown("distance_func", "Distance Function", &["Cosine", "Euclidean", "Dot Product"]).value(json!("Cosine")).advanced())
                .input(InputSpec::str("content_payload_key", "Content Payload Key").value(json!("page_content")).advanced())
                .input(InputSpec::str("metadata_payload_key", "Metadata Payload Key").value(json!("metadata")).advanced())
                .input(embedding),
            kind => remote::template(kind),
        };
        for i in common_inputs() {
            t = t.input(i);
        }
        // Remote components that declare their own search inputs (Langflow's `search_type` options) skip these.
        if !remote::owns_search_inputs(self.kind) {
            // Langflow's default result counts: 10 for LocalDB / Chroma / OpenSearch, 4 for the others.
            let default_k = match self.kind {
                StoreKind::Local | StoreKind::Chroma | StoreKind::OpenSearch => 10,
                _ => 4,
            };
            for i in search_inputs(default_k) {
                t = t.input(i);
            }
        }
        for o in common_outputs() {
            t = t.output(o);
        }
        t
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let embeddings: Arc<dyn EmbeddingModel> = match ctx.input(self.embedding_input()) {
            Some(FlowValue::Embeddings(e)) => e.clone(),
            // AstraDB: the node's embedding-model picker
            #[cfg(feature = "astra")]
            _ if self.kind == StoreKind::AstraDb => crate::astra_search::picked_embeddings(&self.opts, ctx)?,
            _ => return Err(ComponentError::MissingInput(self.embedding_input().into())),
        };
        let (store, persist) = self.backend(ctx)?;
        let collection = opt(ctx, self.collection_input())?.unwrap_or_else(|| "langflow".to_owned());
        let metric = self.metric(ctx)?;
        #[cfg(feature = "astra")]
        let index_embeddings = embeddings.clone();
        let index = Arc::new(VectorStoreIndex::new(store.clone(), embeddings, collection.clone()).with_metric(metric));
        let exec = exec_ctx(ctx);

        if ctx.once("ingest") {
            if remote::drops_old_collection(self.kind, ctx)? {
                store.delete_collection(&collection).await.map_err(nx)?;
            }
            let items = input_data_items(ctx, "ingest_data")?;
            if !items.is_empty() {
                let docs = documents_from(&items, "text");
                #[cfg(feature = "astra")]
                if self.kind == StoreKind::AstraDb {
                    if let Some(field) = opt(ctx, "deletion_field")? {
                        let meta: Vec<_> = docs.iter().map(|d| d.metadata.clone()).collect();
                        crate::astra_search::delete_by_field(&self.opts, ctx, &collection, &field, &meta).await?;
                    }
                }
                let allow_dup = bool_or(ctx, "allow_duplicates", false)?;
                let ids = if allow_dup {
                    None
                } else {
                    // deterministic ids: re-ingesting the same text and metadata replaces the record
                    Some(docs.iter().map(|d| Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{}\u{1}{}", d.page_content, serde_json::Value::Object(d.metadata.clone())).as_bytes()).to_string()).collect())
                };
                index.add_documents(docs, AddOptions { ids, source_id: None }, &exec).await.map_err(nx)?;
                if let Some((local, path)) = &persist {
                    local.save_to_file(path).map_err(nx)?;
                }
            }
        }
        let mmr = opt(ctx, "search_type")?.is_some_and(|s| s.to_ascii_lowercase().starts_with("mmr"));
        let k = int_or(ctx, "number_of_results", 4)?.max(1) as usize;
        match output {
            "vector_store" => Ok(FlowValue::VectorStore(store)),
            "retriever" => Ok(FlowValue::Retriever(Arc::new(IndexRetriever { index, mmr }))),
            _ => {
                let query = opt(ctx, "search_query")?;
                let docs = match query {
                    None => vec![],
                    #[cfg(feature = "astra")]
                    Some(q) if self.kind == StoreKind::AstraDb => {
                        let filter = crate::astra_search::search_filter(ctx)?;
                        if crate::astra_search::hybrid_selected(ctx)? {
                            crate::astra_search::hybrid_search(&self.opts, ctx, &index_embeddings, &collection, &q, k, filter.as_ref()).await?
                        } else if mmr {
                            index.max_marginal_relevance_search(&q, k, (k * 4).max(20), 0.5, filter, &exec).await.map_err(nx)?
                        } else {
                            let hits = index.similarity_search_with_score(&q, k, filter, &exec).await.map_err(nx)?;
                            let min = if opt(ctx, "search_type")?.is_some_and(|s| s.starts_with("Similarity with score")) { float_opt(ctx, "search_score_threshold")?.unwrap_or(0.0) } else { f64::MIN };
                            hits.into_iter().filter(|(_, s)| f64::from(*s) >= min).map(|(d, _)| d).collect()
                        }
                    }
                    Some(q) if mmr => index.max_marginal_relevance_search(&q, k, (k * 4).max(20), 0.5, None, &exec).await.map_err(nx)?,
                    Some(q) => index.similarity_search(&q, k, None, &exec).await.map_err(nx)?,
                };
                let data: Vec<Data> = docs.iter().map(Data::from_document).collect();
                ctx.set_status(json!(format!("{} results", data.len())));
                if output == "dataframe" {
                    return Ok(FlowValue::Table(Table::from_rows(data.into_iter().map(|d| d.data).collect())));
                }
                Ok(FlowValue::List(data.into_iter().map(FlowValue::Data).collect()))
            }
        }
    }
}

/// The store, and for persisted local stores the handle and file to save to.
pub(crate) type Backend = (Arc<dyn VectorStore>, Option<(Arc<InMemoryVectorStore>, std::path::PathBuf)>);

impl VectorStoreComponent {
    fn backend(&self, ctx: &ComponentContext) -> Result<Backend, ComponentError> {
        match self.kind {
            StoreKind::Qdrant => self.qdrant(ctx),
            StoreKind::Chroma if opt(ctx, "chroma_server_host")?.is_some() => self.chroma(ctx),
            StoreKind::Local | StoreKind::Chroma | StoreKind::Faiss => {
                let Some(dir) = opt(ctx, "persist_directory")? else {
                    return Ok((self.opts.vector_store.clone(), None));
                };
                let dir = self.opts.resolve_user_dir_for_write(&dir)?;
                let collection = opt(ctx, self.collection_input())?.unwrap_or_else(|| "langflow".to_owned());
                let safe: String = collection.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
                let file = dir.join(format!("{safe}.json"));
                let store = if file.exists() {
                    Arc::new(InMemoryVectorStore::load_from_file(&file).map_err(nx)?)
                } else {
                    std::fs::create_dir_all(&dir).map_err(err)?;
                    Arc::new(InMemoryVectorStore::new())
                };
                Ok((store.clone() as Arc<dyn VectorStore>, Some((store, file))))
            }
            kind => remote::backend(kind, &self.opts, ctx),
        }
    }

    #[cfg(feature = "qdrant")]
    fn qdrant(&self, ctx: &ComponentContext) -> Result<Backend, ComponentError> {
        let url = match opt(ctx, "url")? {
            Some(u) => u,
            None => {
                let host = opt(ctx, "host")?.unwrap_or_else(|| "localhost".to_owned());
                let port = int_or(ctx, "port", 6333)?;
                let base = if host.contains("://") { format!("{}:{port}", host.trim_end_matches('/')) } else { format!("http://{host}:{port}") };
                match opt(ctx, "prefix")? {
                    Some(p) => format!("{base}/{}", p.trim_matches('/')),
                    None => base,
                }
            }
        };
        let mut cfg = nexura_qdrant::QdrantConfig::new(url);
        if let Some(k) = secret_opt(ctx, "api_key") {
            cfg = cfg.with_api_key(k);
        }
        if let Some(t) = int_opt(ctx, "timeout")?.filter(|t| *t > 0) {
            cfg = cfg.with_timeout(std::time::Duration::from_secs(t as u64));
        }
        Ok((Arc::new(nexura_qdrant::QdrantStore::with_transport(cfg, self.opts.transport_or_default())), None))
    }
    #[cfg(not(feature = "qdrant"))]
    fn qdrant(&self, _ctx: &ComponentContext) -> Result<Backend, ComponentError> {
        Err(ComponentError::build("Qdrant support is not compiled in (enable the `qdrant` feature)"))
    }

    #[cfg(feature = "chroma")]
    fn chroma(&self, ctx: &ComponentContext) -> Result<Backend, ComponentError> {
        let host = opt(ctx, "chroma_server_host")?.unwrap_or_default();
        let port = int_or(ctx, "chroma_server_http_port", 8000)?;
        let scheme = if bool_or(ctx, "chroma_server_ssl_enabled", false)? { "https" } else { "http" };
        let url = if host.contains("://") { host } else { format!("{scheme}://{host}:{port}") };
        Ok((Arc::new(nexura_chroma::ChromaStore::with_transport(nexura_chroma::ChromaConfig::new(url), self.opts.transport_or_default())), None))
    }
    #[cfg(not(feature = "chroma"))]
    fn chroma(&self, _ctx: &ComponentContext) -> Result<Backend, ComponentError> {
        Err(ComponentError::build("Chroma support is not compiled in (enable the `chroma` feature)"))
    }
}
