//! Knowledge bases and RAG for Nexura.
//!
//! * [`chunk`]: offset-exact chunkers (fixed window, recursive character, markdown-aware) and
//!   [`tokens`] estimators.
//! * [`model`]: documents with lineage, index lineage and generations, citations, search hits.
//! * [`kb::KnowledgeBase`]: ingestion (dedupe, chunk, batch-embed, upsert into any
//!   `Arc<dyn VectorStore>` and a [`fulltext::FullTextIndex`]), deletion, generation-switching
//!   reindex and hybrid search with weighted reciprocal rank fusion.
//! * [`parsers`]: MIME detection and parsers for text, Markdown, CSV, JSON, HTML, PDF, DOCX and
//!   ZIP archives (with page spans and archive guards); `KnowledgeBase::ingest_file` and
//!   `ingest_bytes` use them.
//! * [`fulltext`], [`sqlite`], [`postgres`]: keyword indexes (in-memory BM25, SQLite FTS5,
//!   Postgres tsvector).
//! * [`rag::RagPipeline`] and [`tool::SearchKnowledgeTool`]: query rewrite, rerank, token-budgeted
//!   context with citations, grounded answers, and an agent tool.

pub mod chunk;
pub mod fulltext;
pub mod kb;
pub mod model;
pub mod parsers;
pub mod postgres;
pub mod rag;
pub mod search;
pub mod sqlite;
pub mod tokens;
pub mod tool;

pub use chunk::{Chunker, FixedWindowChunker, MarkdownChunker, PageSpan, RecursiveCharacterChunker, TextChunk, DEFAULT_SEPARATORS};
pub use fulltext::{FtsRow, FullTextIndex, InMemoryFullTextIndex, IndexScope, KeywordHit};
pub use kb::{IngestRequest, KnowledgeBase, KnowledgeLimits, DEFAULT_EMBED_CONCURRENCY, DEFAULT_MAX_SCAN};
pub use parsers::{detect_mime, normalize_text, parse_archive, parse_document, ArchiveMember, ArchiveOutput, ParseLimits, ParsedDocument};
pub use model::{
    Citation, Collection, GenerationCatalog, GenerationStatus, IndexGeneration, IndexLineage, IngestOutcome, KnowledgeDocument, SearchHit,
};
pub use postgres::PgFullTextIndex;
pub use rag::{
    ContextPacker, HeuristicReranker, PackedContext, RagAnswer, RagCitation, RagPipeline, RagQuery, RerankFailurePolicy, Reranker, RetrievedItem,
    NO_EVIDENCE_ANSWER, NO_EVIDENCE_CONTEXT, SYSTEM_PROMPT,
};
pub use search::{
    build_hits, extract_query_terms, fts_expression, fuse_rankings, ChunkRow, Fused, SearchRequest, DEFAULT_MIN_VECTOR_SCORE, DEFAULT_RRF_K,
};
pub use sqlite::SqliteFtsIndex;
pub use tokens::{CharacterTokenEstimator, HeuristicTokenEstimator, TokenEstimator, WordTokenEstimator};
pub use tool::SearchKnowledgeTool;
