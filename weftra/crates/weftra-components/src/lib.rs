//! # weftra-components
//!
//! The built-in component library of weftra. Every component registers under the Langflow type key
//! (`ChatInput`, `Prompt Template`, `LanguageModelComponent`, ...) with Langflow's field and output names,
//! so flows exported from Langflow bind to them. See `README.md` for the catalog.
//!
//! ```no_run
//! use std::sync::Arc;
//! use weftra_components::{builtin_registry, BuiltinOptions};
//! use weftra_core::FlowEngine;
//!
//! let opts = BuiltinOptions::default();
//! let registry = Arc::new(builtin_registry(opts.clone()));
//! let engine = Arc::new(FlowEngine::new(registry));
//! opts.engine.bind(&engine); // lets RunFlow / SubFlow run other flows
//! ```
#![warn(missing_docs)]

pub mod agent;
pub mod data;
pub mod embeddings;
pub mod io;
pub mod logic;
pub mod memory;
pub mod models;
pub mod options;
pub mod processing;
pub mod prompt;
pub mod presets;
pub mod tools;
pub(crate) mod util;
pub mod vectorstores;
pub(crate) mod vectorstores_remote;
#[cfg(feature = "mcp")]
pub mod mcp_tools;
#[cfg(feature = "knowledge")]
pub mod knowledge_base;
#[cfg(feature = "sql")]
pub mod sql_query;
// Spec 10 extension slices, each behind its own feature (6.2).
#[cfg(feature = "ext-a")]
mod ext_a;
#[cfg(feature = "ext-b")]
mod ext_b;
#[cfg(feature = "ext-c")]
#[cfg(feature = "astra")]
mod astra_search;
mod ext_c;
#[cfg(feature = "ext-d")]
mod ext_d;
#[cfg(feature = "ext-d-media")]
mod ext_d_media;

use weftra_core::ComponentRegistry;

/// Slice (a) helpers the server uses: webhook display fields, trigger configuration validation.
#[cfg(feature = "ext-a")]
pub use ext_a::data::{fill_webhook_fields, validate_cron_expression, validate_payload_schema, validate_timezone, webhook_curl, InboundWebhookTrigger, ScheduleTrigger, TRIGGER_EVENT_FIELD};
/// Keys registered by slice (a).
#[cfg(feature = "ext-a")]
pub use ext_a::KEYS as SLICE_A_KEYS;
pub use memory::InMemoryMessageStore;
pub use models::Provider;
pub use options::{
    kb_workspace, BuiltinOptions, DirFileStore, EngineHandle, FileRecord, FileStore, FlowLoader, FlowSummary, InMemoryKnowledgeRegistry, InMemoryMcpServers, InMemoryMemoryBases, KbColumnConfig, KbInfo,
    KbIngestReport, KnowledgeRegistry, McpServerConfig, McpServerResolver, MemoryBaseInfo, MemoryBaseRegistry, NetworkPolicy, ServerInfo, StaticFlowLoader, StaticServerInfo,
};

/// Extra aliases beyond the core defaults: display names and legacy keys seen in older flow exports.
const EXTRA_ALIASES: &[(&str, &str)] = &[
    ("Combine Text", "CombineText"),
    ("Split Text", "SplitText"),
    ("Parse Data", "ParseData"),
    ("Data to Message", "ParseData"),
    ("RegexExtractor", "RegexExtractorComponent"),
    ("Regex Extractor", "RegexExtractorComponent"),
    ("JSON Cleaner", "JSONCleaner"),
    ("Message History", "Memory"),
    ("MessageStore", "StoreMessage"),
    ("Chroma DB", "Chroma"),
    ("ChromaVectorStoreComponent", "Chroma"),
    ("Qdrant", "QdrantVectorStoreComponent"),
    ("OpenAI", "OpenAIModel"),
    ("Anthropic", "AnthropicModel"),
    ("GroqModel", "GroqModel"),
    ("MistralAIModel", "MistralModel"),
    ("DeepSeekModel", "DeepSeekModelComponent"),
    ("OpenRouter", "OpenRouterComponent"),
    ("CohereModel", "CohereModel"),
    ("EmbeddingModelComponent", "EmbeddingModel"),
    ("IDGeneratorComponent", "IDGenerator"),
    ("CurrentDateComponent", "CurrentDate"),
    ("Run Flow", "RunFlow"),
    ("Sub Flow", "SubFlow"),
    ("API Request", "APIRequest"),
    ("Directory Loader", "Directory"),
    ("Read File", "File"),
    ("PineconeVectorStoreComponent", "Pinecone"),
    ("WeaviateVectorStoreComponent", "Weaviate"),
    ("MilvusVectorStoreComponent", "Milvus"),
    ("ElasticsearchVectorStoreComponent", "Elasticsearch"),
    ("OpenSearch", "OpenSearchVectorStoreComponent"),
    ("AstraDBVectorStoreComponent", "AstraDB"),
    ("PGVector", "pgvector"),
    ("PGVectorStoreComponent", "pgvector"),
    ("RedisVectorStoreComponent", "Redis"),
    ("MongoDB Atlas", "MongoDBAtlasVector"),
    ("MongoVectorStoreComponent", "MongoDBAtlasVector"),
    ("AzureOpenAI", "AzureOpenAIModel"),
    ("AzureChatOpenAIComponent", "AzureOpenAIModel"),
    ("AzureOpenAIEmbeddingsComponent", "AzureOpenAIEmbeddings"),
    ("XAIModel", "xAIModel"),
    ("XAIModelComponent", "xAIModel"),
    ("PerplexityComponent", "PerplexityModel"),
    ("NVIDIAModel", "NVIDIAModelComponent"),
    ("NVIDIAEmbeddings", "NVIDIAEmbeddingsComponent"),
    ("HuggingFaceEndpointsComponent", "HuggingFaceModel"),
    ("ChatVertexAIComponent", "VertexAiModel"),
    ("VertexAIEmbeddingsComponent", "VertexAIEmbeddings"),
    ("MCPToolsComponent", "MCPTools"),
    ("SQLQuery", "SQLComponent"),
    ("SQL Database", "SQLComponent"),
];

/// Register every built-in component (respecting cargo features) in a registry that also carries the core
/// aliases (`Prompt` -> `Prompt Template`, `Loop` -> `LoopComponent`, ...).
pub fn builtin_registry(opts: BuiltinOptions) -> ComponentRegistry {
    use models::{Provider, ProviderModel};
    let mut r = ComponentRegistry::with_default_aliases();
    // inputs / outputs
    r.register(io::ChatInput::new(opts.clone())).register(io::TextInput).register(io::ChatOutput::new(opts.clone())).register(io::TextOutput);
    // prompts and processing
    r.register(prompt::PromptTemplateComponent)
        .register(processing::CombineText)
        .register(processing::Parser)
        .register(processing::ParseData)
        .register(processing::SplitText)
        .register(processing::DataToDataFrame)
        .register(processing::FilterData)
        .register(processing::SelectData)
        .register(processing::JsonCleaner)
        .register(processing::RegexExtractor)
        .register(processing::TextOperations)
        .register(processing::TypeConverter)
        .register(processing::MessageToData)
        .register(processing::Pass);
    // models
    r.register(models::LanguageModel::new(opts.clone()));
    for p in Provider::available() {
        if p != Provider::Fake {
            r.register(ProviderModel::new(opts.clone(), p));
        }
    }
    // embeddings
    r.register(embeddings::EmbeddingModelComponent::new(opts.clone()));
    for p in [Provider::OpenAI, Provider::Google, Provider::Ollama, Provider::Cohere, Provider::Bedrock] {
        if Provider::available().contains(&p) {
            r.register(embeddings::ProviderEmbeddings::new(opts.clone(), p));
        }
    }
    // vector stores
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Local));
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Chroma));
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Qdrant));
    #[cfg(feature = "pinecone")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Pinecone));
    #[cfg(feature = "weaviate")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Weaviate));
    #[cfg(feature = "milvus")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Milvus));
    #[cfg(feature = "elastic")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Elasticsearch));
    #[cfg(feature = "elastic")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::OpenSearch));
    #[cfg(feature = "astra")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::AstraDb));
    #[cfg(feature = "pgvector")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::PgVector));
    #[cfg(feature = "redis")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::Redis));
    #[cfg(feature = "mongodb")]
    r.register(vectorstores::VectorStoreComponent::new(opts.clone(), vectorstores::StoreKind::MongoDbAtlas));
    // provider presets (OpenAI-compatible and Vertex AI) and their embeddings
    #[cfg(feature = "azure")]
    r.register(presets::PresetModel::new(opts.clone(), presets::PresetModelKind::Azure));
    #[cfg(feature = "azure")]
    r.register(presets::PresetEmbeddings::new(opts.clone(), presets::PresetEmbeddingKind::Azure));
    #[cfg(feature = "xai")]
    r.register(presets::PresetModel::new(opts.clone(), presets::PresetModelKind::XAi));
    #[cfg(feature = "perplexity")]
    r.register(presets::PresetModel::new(opts.clone(), presets::PresetModelKind::Perplexity));
    #[cfg(feature = "nvidia")]
    r.register(presets::PresetModel::new(opts.clone(), presets::PresetModelKind::Nvidia));
    #[cfg(feature = "nvidia")]
    r.register(presets::PresetEmbeddings::new(opts.clone(), presets::PresetEmbeddingKind::Nvidia));
    #[cfg(feature = "huggingface")]
    r.register(presets::PresetModel::new(opts.clone(), presets::PresetModelKind::HuggingFace));
    #[cfg(feature = "vertex")]
    r.register(presets::PresetModel::new(opts.clone(), presets::PresetModelKind::Vertex));
    #[cfg(feature = "vertex")]
    r.register(presets::PresetEmbeddings::new(opts.clone(), presets::PresetEmbeddingKind::Vertex));
    // data
    r.register(data::FileComponent::new(opts.clone()))
        .register(data::DirectoryComponent::new(opts.clone()))
        .register(data::UrlComponent::new(opts.clone()))
        .register(data::ApiRequest::new(opts.clone()));
    // logic
    r.register(logic::ConditionalRouter)
        .register(logic::DataConditionalRouter)
        .register(logic::LoopComponent)
        .register(logic::RunFlow::new(opts.clone()))
        .register(logic::SubFlow::new(opts.clone()));
    // agents, tools, utilities, memory
    r.register(agent::AgentComponent::new(opts.clone())).register(agent::StructuredOutput::new(opts.clone()));
    // integrations: MCP tools, knowledge base retrieval, read-only SQL
    #[cfg(feature = "mcp")]
    r.register(mcp_tools::McpToolsComponent::new(opts.clone()));
    #[cfg(feature = "knowledge")]
    r.register(knowledge_base::KnowledgeBaseComponent::new(opts.clone()));
    #[cfg(feature = "sql")]
    r.register(sql_query::SqlComponent::new(opts.clone()));
    r.register(tools::CalculatorComponent).register(tools::CalculatorToolComponent).register(tools::CurrentDate).register(tools::IdGenerator);
    r.register(memory::MemoryComponent::new(opts.clone())).register(memory::StoreMessage::new(opts.clone()));
    // spec 10 slices
    #[cfg(feature = "ext-a")]
    ext_a::register(&mut r, &opts);
    #[cfg(feature = "ext-b")]
    ext_b::register(&mut r, &opts);
    #[cfg(feature = "ext-c")]
    ext_c::register(&mut r, &opts);
    #[cfg(feature = "ext-d")]
    ext_d::register(&mut r, &opts);
    #[cfg(feature = "ext-d-media")]
    ext_d_media::register(&mut r, &opts);
    let _ = &opts;
    for (alias, canonical) in EXTRA_ALIASES {
        if alias != canonical && r.canonical_name(canonical).is_some() {
            r.register_alias(alias, canonical);
        }
    }
    r
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_templates;
#[cfg(test)]
mod tests_host;
#[cfg(test)]
mod tests_file_isolation;
#[cfg(all(test, feature = "astra"))]
mod tests_astra;
