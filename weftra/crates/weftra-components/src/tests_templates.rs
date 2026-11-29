//! Template shape of the remote vector stores, provider presets and integrations: type keys, field names, input
//! kinds, dropdown options and outputs (Langflow names). Component features gate the cases that need them.

use weftra_core::wire::FrontendNode;
use weftra_core::ComponentRegistry;
use serde_json::json;

use crate::*;

fn reg() -> ComponentRegistry {
    builtin_registry(BuiltinOptions::default())
}

fn node(r: &ComponentRegistry, ty: &str) -> FrontendNode {
    r.frontend_node(ty).unwrap_or_else(|| panic!("{ty} not registered"))
}

fn outputs(n: &FrontendNode) -> Vec<(String, Vec<String>)> {
    n.outputs().iter().map(|o| (o.name_str().to_owned(), o.types_slice().to_vec())).collect()
}

fn assert_input(n: &FrontendNode, name: &str, input_type: &str) {
    let f = n.field(name).unwrap_or_else(|| panic!("missing field {name}"));
    assert_eq!(f.input_type.as_str(), Some(input_type), "{name} _input_type");
}

fn assert_secret(n: &FrontendNode, name: &str) {
    let f = n.field(name).unwrap_or_else(|| panic!("missing field {name}"));
    assert!(f.is_secret(), "{name} must be a secret input");
}

fn assert_options(n: &FrontendNode, name: &str, options: &[&str]) {
    let f = n.field(name).unwrap_or_else(|| panic!("missing field {name}"));
    assert_eq!(f.options.get().unwrap(), &json!(options), "{name} options");
}

/// The standard vector store outputs and shared inputs of every store component.
fn assert_store_shape(n: &FrontendNode, embedding: &str) {
    // AstraDB has the model picker (which also takes an Embeddings connection); the others a plain handle
    assert_input(n, embedding, if embedding == "embedding_model" { "ModelInput" } else { "HandleInput" });
    assert_eq!(n.field(embedding).unwrap().input_types_slice(), ["Embeddings"]);
    assert_input(n, "ingest_data", "HandleInput");
    assert!(n.field("ingest_data").unwrap().is_list_field());
    assert_input(n, "search_query", "QueryInput");
    assert_input(n, "number_of_results", "IntInput");
    let o = outputs(n);
    assert_eq!(o[0], ("search_results".to_owned(), vec!["Data".to_owned(), "JSON".to_owned()]));
    assert_eq!(o[1].0, "dataframe");
    assert!(o.iter().any(|(name, t)| name == "vector_store" && t == &["VectorStore"]));
    assert!(o.iter().any(|(name, t)| name == "retriever" && t == &["Retriever"]));
}

#[cfg(feature = "pinecone")]
#[test]
fn pinecone_template() {
    let r = reg();
    let n = node(&r, "Pinecone");
    assert_store_shape(&n, "embedding");
    assert_input(&n, "index_name", "StrInput");
    assert_input(&n, "namespace", "StrInput");
    assert_options(&n, "distance_strategy", &["Cosine", "Euclidean", "Dot Product"]);
    assert_secret(&n, "pinecone_api_key");
    assert_eq!(r.canonical_name("PineconeVectorStoreComponent"), Some("Pinecone"));
}

#[cfg(feature = "weaviate")]
#[test]
fn weaviate_template() {
    let r = reg();
    let n = node(&r, "Weaviate");
    assert_store_shape(&n, "embedding");
    assert_input(&n, "url", "StrInput");
    assert_secret(&n, "api_key");
    assert_input(&n, "index_name", "StrInput");
    assert_eq!(r.canonical_name("WeaviateVectorStoreComponent"), Some("Weaviate"));
}

#[cfg(feature = "milvus")]
#[test]
fn milvus_template() {
    let r = reg();
    let n = node(&r, "Milvus");
    assert_store_shape(&n, "embedding");
    for f in ["collection_name", "uri", "password", "timeout", "drop_old"] {
        assert!(n.field(f).is_some(), "milvus lacks {f}");
    }
    assert_secret(&n, "password");
    assert_input(&n, "drop_old", "BoolInput");
}

#[cfg(feature = "elastic")]
#[test]
fn elasticsearch_and_opensearch_templates() {
    let r = reg();
    let es = node(&r, "Elasticsearch");
    assert_store_shape(&es, "embedding");
    for f in ["elasticsearch_url", "cloud_id", "index_name", "username", "password", "api_key", "search_type"] {
        assert!(es.field(f).is_some(), "elasticsearch lacks {f}");
    }
    assert_options(&es, "search_type", &["similarity", "mmr"]);
    assert_secret(&es, "password");
    assert_secret(&es, "api_key");

    let os = node(&r, "OpenSearchVectorStoreComponent");
    assert_store_shape(&os, "embedding");
    assert_options(&os, "engine", &["lucene", "faiss"]);
    assert_options(&os, "space_type", &["l2", "cosinesimil", "innerproduct"]);
    assert_options(&os, "auth_mode", &["basic", "jwt"]);
    for f in ["opensearch_url", "index_name", "username", "password", "jwt_token", "request_timeout"] {
        assert!(os.field(f).is_some(), "opensearch lacks {f}");
    }
    assert_eq!(r.canonical_name("OpenSearch"), Some("OpenSearchVectorStoreComponent"));
}

#[cfg(feature = "astra")]
#[test]
fn astra_db_template() {
    let r = reg();
    let n = node(&r, "AstraDB");
    assert_store_shape(&n, "embedding_model");
    assert_input(&n, "api_endpoint", "StrInput");
    assert_secret(&n, "token");
    assert_options(&n, "search_type", &["Similarity", "Similarity with score threshold", "MMR (Max Marginal Relevance)"]);
    assert_options(&n, "search_method", &["Hybrid Search", "Vector Search"]);
    for f in ["reranker", "lexical_terms", "advanced_search_filter", "search_score_threshold"] {
        assert!(n.field(f).is_some(), "missing {f}");
    }
    assert!(n.field("keyspace").is_some() && n.field("collection_name").is_some());
}

#[cfg(feature = "pgvector")]
#[test]
fn pgvector_template() {
    let r = reg();
    let n = node(&r, "pgvector");
    assert_store_shape(&n, "embedding");
    assert_secret(&n, "pg_server_url");
    assert_input(&n, "collection_name", "StrInput");
    assert_eq!(r.canonical_name("PGVector"), Some("pgvector"));
}

#[cfg(feature = "redis")]
#[test]
fn redis_template() {
    let r = reg();
    let n = node(&r, "Redis");
    assert_store_shape(&n, "embedding");
    assert_secret(&n, "redis_server_url");
    assert_input(&n, "redis_index_name", "StrInput");
}

#[cfg(feature = "mongodb")]
#[test]
fn mongodb_atlas_template() {
    let r = reg();
    let n = node(&r, "MongoDBAtlasVector");
    assert_store_shape(&n, "embedding");
    assert_secret(&n, "mongodb_atlas_cluster_uri");
    assert_options(&n, "similarity", &["cosine", "euclidean", "dotProduct"]);
    for f in ["db_name", "collection_name", "filter_field"] {
        assert!(n.field(f).is_some(), "mongodb lacks {f}");
    }
    assert_eq!(r.canonical_name("MongoDB Atlas"), Some("MongoDBAtlasVector"));
}

#[cfg(feature = "azure")]
#[test]
fn azure_openai_model_and_embeddings_templates() {
    let r = reg();
    let m = node(&r, "AzureOpenAIModel");
    for f in ["azure_endpoint", "azure_deployment", "api_key", "api_version", "temperature", "max_tokens", "input_value", "stream"] {
        assert!(m.field(f).is_some(), "azure model lacks {f}");
    }
    assert_secret(&m, "api_key");
    assert_eq!(outputs(&m), [("text_output".to_owned(), vec!["Message".to_owned()]), ("model_output".to_owned(), vec!["LanguageModel".to_owned()])]);

    let e = node(&r, "AzureOpenAIEmbeddings");
    assert_eq!(outputs(&e), [("embeddings".to_owned(), vec!["Embeddings".to_owned()])]);
    for f in ["model", "azure_endpoint", "azure_deployment", "api_version", "api_key", "dimensions"] {
        assert!(e.field(f).is_some(), "azure embeddings lacks {f}");
    }
    assert_secret(&e, "api_key");
    assert_eq!(r.canonical_name("AzureOpenAI"), Some("AzureOpenAIModel"));
}

#[cfg(feature = "xai")]
#[test]
fn xai_model_template() {
    let r = reg();
    let n = node(&r, "xAIModel");
    assert_options(&n, "model_name", &["grok-2-latest"]);
    assert_secret(&n, "api_key");
    assert_eq!(n.field("api_key").unwrap().value.get().unwrap(), "XAI_API_KEY");
    for f in ["base_url", "temperature", "seed", "max_tokens", "model_kwargs"] {
        assert!(n.field(f).is_some(), "xAI lacks {f}");
    }
    assert_eq!(outputs(&n)[1].0, "model_output");
    assert_eq!(r.canonical_name("XAIModel"), Some("xAIModel"));
}

#[cfg(feature = "perplexity")]
#[test]
fn perplexity_model_template() {
    let r = reg();
    let n = node(&r, "PerplexityModel");
    assert_secret(&n, "api_key");
    assert_eq!(n.field("model_name").unwrap().value.get().unwrap(), "llama-3.1-sonar-small-128k-online");
    for f in ["max_tokens", "temperature", "top_p"] {
        assert!(n.field(f).is_some(), "perplexity lacks {f}");
    }
    assert_eq!(r.canonical_name("PerplexityComponent"), Some("PerplexityModel"));
}

#[cfg(feature = "nvidia")]
#[test]
fn nvidia_templates() {
    let r = reg();
    let m = node(&r, "NVIDIAModelComponent");
    assert_secret(&m, "api_key");
    for f in ["model_name", "base_url", "temperature", "seed", "max_tokens"] {
        assert!(m.field(f).is_some(), "nvidia model lacks {f}");
    }
    assert_eq!(r.canonical_name("NVIDIAModel"), Some("NVIDIAModelComponent"));

    let e = node(&r, "NVIDIAEmbeddingsComponent");
    assert_eq!(outputs(&e), [("embeddings".to_owned(), vec!["Embeddings".to_owned()])]);
    assert_options(&e, "model", &["nvidia/nv-embed-v1", "snowflake/arctic-embed-I"]);
    assert_secret(&e, "nvidia_api_key");
    assert_eq!(r.canonical_name("NVIDIAEmbeddings"), Some("NVIDIAEmbeddingsComponent"));
}

#[cfg(feature = "huggingface")]
#[test]
fn huggingface_router_template() {
    let r = reg();
    let n = node(&r, "HuggingFaceModel");
    assert_secret(&n, "huggingfacehub_api_token");
    assert_eq!(n.field("model_id").unwrap().value.get().unwrap(), "meta-llama/Llama-3.3-70B-Instruct");
    for f in ["custom_model", "max_new_tokens", "top_p", "temperature"] {
        assert!(n.field(f).is_some(), "huggingface lacks {f}");
    }
    assert_eq!(outputs(&n)[0].0, "text_output");
}

#[cfg(feature = "vertex")]
#[test]
fn vertex_templates() {
    let r = reg();
    let m = node(&r, "VertexAiModel");
    assert_secret(&m, "credentials");
    for f in ["model_name", "project", "location", "max_output_tokens", "temperature", "top_k", "top_p"] {
        assert!(m.field(f).is_some(), "vertex model lacks {f}");
    }
    assert_eq!(m.field("location").unwrap().value.get().unwrap(), "us-central1");
    let e = node(&r, "VertexAIEmbeddings");
    assert_secret(&e, "credentials");
    assert_eq!(e.field("model_name").unwrap().value.get().unwrap(), "textembedding-gecko");
    assert_eq!(outputs(&e), [("embeddings".to_owned(), vec!["Embeddings".to_owned()])]);
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_tools_template() {
    let r = reg();
    let n = node(&r, "MCPTools");
    assert_input(&n, "mcp_server", "McpInput");
    assert_secret(&n, "api_key");
    assert_input(&n, "headers", "DictInput");
    for f in ["tool_execution_timeout", "tool_prefix"] {
        assert!(n.field(f).is_some(), "MCPTools lacks {f}");
    }
    assert_eq!(outputs(&n), [("response".to_owned(), vec!["DataFrame".to_owned(), "Table".to_owned()]), ("tools".to_owned(), vec!["Tool".to_owned()])]);
    assert_eq!(r.canonical_name("MCPToolsComponent"), Some("MCPTools"));
}

#[cfg(feature = "knowledge")]
#[test]
fn knowledge_base_template() {
    let r = reg();
    let n = node(&r, "KnowledgeBase");
    assert_input(&n, "collection_id", "StrInput");
    assert_input(&n, "search_query", "QueryInput");
    assert_input(&n, "top_k", "IntInput");
    assert_input(&n, "include_metadata", "BoolInput");
    assert_eq!(outputs(&n), [("retrieve_data".to_owned(), vec!["Table".to_owned()]), ("tool".to_owned(), vec!["Tool".to_owned()])]);
}

#[cfg(feature = "sql")]
#[test]
fn sql_component_template() {
    let r = reg();
    let n = node(&r, "SQLComponent");
    assert_secret(&n, "database_url");
    assert_input(&n, "query", "MultilineInput");
    assert_input(&n, "max_rows", "IntInput");
    assert_eq!(outputs(&n), [("run_sql_query".to_owned(), vec!["DataFrame".to_owned(), "Table".to_owned()])]);
    assert_eq!(r.canonical_name("SQLQuery"), Some("SQLComponent"));
    assert_eq!(r.canonical_name("SQL Database"), Some("SQLComponent"));
}
