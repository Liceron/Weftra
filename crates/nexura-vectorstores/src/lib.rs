//! # nexura-vectorstores
//!
//! Backend-agnostic vector-store layer built on `nexura_core::vectorstore`:
//!
//! * [`memory::InMemoryVectorStore`]: a complete `VectorStore` (all metrics, all filters,
//!   JSON persistence).
//! * [`index::VectorStoreIndex`]: a LangChain-style high-level API (`add_documents`,
//!   `similarity_search*`, `max_marginal_relevance_search`, `delete`, `get_by_ids`) over any
//!   `Arc<dyn VectorStore>` plus `Arc<dyn EmbeddingModel>`.
//! * [`retriever`]: the [`Retriever`] trait, vector-store retriever (similarity / MMR / score
//!   threshold), multi-query dedupe and contextual-compression / reranker hooks.
//! * [`bm25::BM25Retriever`] and [`ensemble::EnsembleRetriever`] (weighted Reciprocal Rank Fusion).
//! * [`conformance::run_conformance`]: a reusable contract test-suite for any `VectorStore`.

pub mod bm25;
pub mod conformance;
pub mod ensemble;
pub mod index;
pub mod memory;
pub mod mmr;
pub mod retriever;

pub use bm25::{tokenize, BM25Params, BM25Retriever};
pub use ensemble::{weighted_rrf, EnsembleRetriever, DEFAULT_RRF_K};
pub use index::{AddOptions, VectorStoreIndex, DEFAULT_BATCH_SIZE, DEFAULT_MAX_CONCURRENCY};
pub use memory::InMemoryVectorStore;
pub use mmr::maximal_marginal_relevance;
pub use retriever::{
    dedupe_documents, ContextualCompressionRetriever, DocumentCompressor, MultiQueryRetriever, QueryExpander, RerankCompressor,
    Reranker, Retriever, SearchMode, VectorStoreRetriever,
};
