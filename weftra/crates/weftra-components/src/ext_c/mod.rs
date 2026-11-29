//! Slice (c) components: vector stores, chat memories, knowledge, loaders, splitters, file ingestion (spec 10, 1.6.3). Owner: S2.
//!
//! | Key | Display name | Backing |
//! |---|---|---|
//! | `Knowledge`, `KnowledgeIngestion` | Knowledge, Knowledge Ingestion | host `KnowledgeRegistry` (`knowledge.rs`) |
//! | `MemoryBase` | Memory Base | host `MemoryBaseRegistry` |
//! | `CharacterTextSplitter`, `RecursiveCharacterTextSplitter`, `LanguageRecursiveTextSplitter`, `NaturalLanguageTextSplitter`, `SemanticTextSplitter`, `HtmlLinkExtractor` | splitters | `nexura-text` (`splitters.rs`) |
//! | `SaveToFile` (Write File) | local / host `FileStore` / S3 | `files.rs` |
//! | `FileContentRetriever`, `CSVtoData`, `JSONtoData`, `VideoFile`, `FileSystemTool` | loaders | `nexura-text`, `nexura-tools` filesystem |
//! | `Unstructured`, `DoclingRemote` | Unstructured API, Docling Serve | REST (`docs.rs`) |
//! | `RedisChatMemory`, `ValkeyChatMemory` | chat memories | `redis` list per session (`memories.rs`) |
//! | `Cassandra`, `SupabaseVectorStore`, `HCD`, `Valkey`, `FAISS` | vector stores | `VectorStoreComponent` over `nexura-cassandra`, `nexura-supabase`, `nexura-astra`, `nexura-redis`, the in-process store |
//! | `have` deltas | `File` (PDF, DOCX, ZIP, images, host file ids), `Directory` (`load_hidden`, depth), `KnowledgeBase` (named bases) | `data.rs`, `knowledge_base.rs` |
//!
//! Not implemented (reasons in the S2 report): `Clickhouse`, `Couchbase`, `Upstash`, `Vectara` (new `VectorStore` impls),
//! `OpenSearchVectorStoreComponentMultimodalMultiEmbedding`, `AstraDBChatMemory`, `CassandraChatMemory`, `mem0_chat_memory`,
//! SaveToFile to Google Drive.
//!
//! Divergences: the `knowledge_base` / `memory_base` dropdowns are filled by `update_build_config` only on a multi-thread
//! tokio runtime and for the standalone (no user) scope, because the hook has no run context; `include_embeddings`
//! returns a `null` column (the knowledge base does not expose vectors); `NaturalLanguageTextSplitter` uses the rule-based
//! sentence splitter instead of NLTK; `FAISS` persists JSON, not a binary index; `Cassandra` takes contact points (no Astra
//! secure bundle) and ignores `ttl_seconds`, `search_filter`, `body_search`; `HCD` ignores `ca_certificate` and the bulk
//! concurrency fields; `File` never deletes files and ignores `advanced_mode` (no Docling inline).

pub(crate) mod http;
#[allow(clippy::duplicate_mod)]
mod kbutil;
mod docs;
mod files;
mod knowledge;
mod memories;
mod splitters;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_files;
#[cfg(test)]
mod tests_templates;

use weftra_core::ComponentRegistry;

use crate::options::BuiltinOptions;

/// Register the slice's components (called by [`crate::builtin_registry`] when the `ext-c` feature is on).
pub(crate) fn register(r: &mut ComponentRegistry, opts: &BuiltinOptions) {
    knowledge::register(r, opts);
    splitters::register(r, opts);
    files::register(r, opts);
    memories::register(r, opts);
    docs::register(r, opts);
    use crate::vectorstores::{StoreKind, VectorStoreComponent};
    r.register(VectorStoreComponent::new(opts.clone(), StoreKind::Faiss));
    #[cfg(feature = "cassandra")]
    r.register(VectorStoreComponent::new(opts.clone(), StoreKind::Cassandra));
    #[cfg(feature = "supabase")]
    r.register(VectorStoreComponent::new(opts.clone(), StoreKind::Supabase));
    #[cfg(feature = "astra")]
    r.register(VectorStoreComponent::new(opts.clone(), StoreKind::Hcd));
    #[cfg(feature = "redis")]
    r.register(VectorStoreComponent::new(opts.clone(), StoreKind::Valkey));
}
