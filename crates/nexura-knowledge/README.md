# nexura-knowledge

Knowledge bases and RAG for Nexura (Rust port of Python `nexura_runtime.knowledge`: chunkers, hybrid index, retrieval pipeline).
Built on `nexura-core` (`VectorStore`, `EmbeddingModel`, `ChatModel`, `Tool`, `Filter`), `nexura-vectorstores` (weighted RRF, BM25) and
`nexura-text` (loaders). Any `Arc<dyn VectorStore>` works; the full-text side is a `FullTextIndex` trait.

```rust
use std::sync::Arc;
use nexura_core::ExecutionContext;
use nexura_knowledge::*;

# async fn demo(store: Arc<dyn nexura_core::VectorStore>, emb: Arc<dyn nexura_core::EmbeddingModel>, chat: Arc<dyn nexura_core::ChatModel>) -> nexura_core::Result<()> {
let ctx = ExecutionContext::new();
let fts = Arc::new(SqliteFtsIndex::in_memory().await?);
let kb = Arc::new(KnowledgeBase::new(store, emb, fts).with_chunker(Arc::new(MarkdownChunker::new(500, 50)?)));
kb.ingest(IngestRequest::new("ws", "docs", "guide.md", "# Intro\nhello"), &ctx).await?;
let hits = kb.search(&SearchRequest::new("ws", "docs", "hello"), &ctx).await?;
let answer = RagPipeline::new(kb.clone()).with_chat_model(chat).answer(&RagQuery::new("ws", "docs", "say hello"), &ctx).await?;
let tool = SearchKnowledgeTool::new(kb, "ws", "docs"); // nexura_core::Tool
# Ok(()) }
```

## Features
- **Chunkers** (code-point offsets, `text[start..end] == chunk.text`): `FixedWindowChunker`, `RecursiveCharacterChunker` (separator
  hierarchy, overlap by whole spans, hard split to `chunk_size`), `MarkdownChunker` (breadcrumb `headings`, `Introduction` section),
  `max_chunk_tokens`, page assignment by span overlap, deterministic `chk_` ids. Estimators: `HeuristicTokenEstimator`,
  `CharacterTokenEstimator`, `WordTokenEstimator` (1.33/word).
- **Model**: `IndexLineage` (`lin_` id), `IndexGeneration` + `GenerationCatalog` (`gen_<n>_<lineage[..8]>`, building/active/retired/dropped,
  atomic `activate`), `KnowledgeDocument` (hash, version, offsets), `Citation`, `SearchHit`.
- **KnowledgeBase**: collections, ingest (limits, dedupe by title/hash, same-title replace keeps id and bumps `version`, batch embedding with a
  `(model, content hash)` cache, vector + FTS upsert, stale chunk removal), `ingest_loader` (nexura-text), `delete_document`,
  `delete_collection`, `purge_workspace`, `reindex` (build new generation, switch atomically, retire and delete old; a failed build leaves the
  old generation active), embedder lineage check (`EMBEDDING_LINEAGE_MISMATCH` until reindex).
- **Full text**: `InMemoryFullTextIndex` (BM25 via nexura-vectorstores), `SqliteFtsIndex` (FTS5 `hk_fts`, `bm25()`, `unicode61`, extra
  `generation_id` column), `PgFullTextIndex` + SQL builders (`tsvector`, GIN, `ts_rank_cd` x idf as in the Python Postgres index).
- **Hybrid search**: Python `hybrid.py` semantics: term extraction, pool `max(4k, 20)`, strict cosine floor 0.05, weighted RRF normalised by the best
  possible score, tie-breaks (both rankers, keyword rank, vector score, chunk id), `min_score`, highlights (code points and UTF-16), snippets,
  citations; `Filter` over chunk metadata (`document_id`, `title`, `headings`, `metadata.<key>`).
- **Parsers** (`nexura_knowledge::parsers`, offline): `detect_mime` (magic bytes, HTML sniffing, extension, JSON/CSV structure, UTF-8;
  DOCX recognised by `word/document.xml`), plain text and Markdown (form feeds as pages), CSV (100-row pages), JSON (pretty-printed), HTML
  (`nexura_text::loader::strip_html`), PDF (`lopdf`, text layer, one page span per PDF page, scanned PDFs rejected as `OCR_REQUIRED`),
  DOCX (`zip` + a tag walk over `w:p`/`w:t`/`w:tab`/`w:br`, entities decoded), ZIP (one document per supported member, titled
  `archive.zip/member/path`). `KnowledgeBase::ingest_bytes` and `ingest_file` run detection, parsing and `ingest`; both return `Vec<IngestOutcome>`.
  `ParseLimits` defaults: 20 MB raw input, 500 pages, 50 MB expansion (Python values), 1000 archive members, compression ratio 100:1.
- **Vector scan bound**: `KnowledgeBase::with_max_scan` (default `DEFAULT_MAX_SCAN` = 20 000, Python `max_scan`) restricts the vector ranker to the
  newest chunks, newest documents first. The keyword ranker is not bounded, as in Python.
- **RAG**: `RagPipeline` (optional query rewrite, retrieve, `Reranker` hook + `HeuristicReranker`, `ContextPacker` token budget, grounded answer,
  `[n]` marker validation, extractive fallback), `SearchKnowledgeTool` (`search_knowledge`, JSON `{context, citations}`).

## Verified vs not
Verified by tests (no network): chunkers, estimators, RRF numbers computed by hand, FTS5 ranking on in-memory SQLite, generation switch (incl. failed
rebuild and searches during reindex), idempotent ingest, filters, end-to-end RAG with `FakeEmbeddings`/`FakeChatModel`, tool output shape.
Parsers: MIME detection, PDF page spans (fixture written with lopdf), DOCX XML walk, HTML, CSV/JSON, ZIP guards (traversal names, expansion,
ratio, member count; all rejected before anything is ingested), `ingest_file` size and path checks, `max_scan` newest-first bound.
**Not verified**: encrypted PDFs (no fixture), real-world PDFs and DOCX files from other producers, and Python output parity on shared fixtures.
**Not verified**: Postgres (SQL builders unit-tested; the live test is `#[ignore]` and needs `NEXURA_TEST_POSTGRES_URL`; the SQL has not run on a server).

## Known differences from Python
- Registry (documents, generations) is in memory; vectors/FTS persist only as far as the chosen backends do.
- Parsers, deviations from Python `ingest/parsers.py`:
  - ZIP: one document per supported member (Python merges all members into one text, parsed as plain text). Binary, nested-archive and
    blank members are skipped and counted; nested archives are never expanded. Member count and the ratio guard are additions.
  - PDF is text only (no OCR, no encrypted files, no decompression-size guard on PDF streams). Encrypted PDFs are rejected, as in Python.
  - `normalize_text` strips Unicode control characters (Cc) and the BOM but not other `C*` categories such as ZWJ/ZWNJ (Python strips them).
  - CSV page spans index into the document text. Python's spans index into each page's own text.
  - Markdown MIME is `text/markdown` (Python maps `.md` to `text/plain`). DOCX and ZIP-member detection are additions.
  - `max_file_bytes` (5 MB) still applies to the normalized text through `ingest`, so a large PDF can be rejected after parsing.
- `max_scan` uses document sequence numbers, not SQLite rowids. Re-ingesting a document with changed text counts as a new write and moves it to the
  front. Deleted chunks are not counted. The vector ranker's cosine scores are `f32` from the store.
- Chunk config hash uses nexura-core canonical JSON (non-ASCII separators hash differently from Python's `ensure_ascii`).
- `\w` term matching is Rust's Unicode `\w` plus Devanagari/Indic marks. Packer omits the page label when pages are unknown.
- Reranker oversamples `2 * top_k` before reranking; `/answer` language handling is not ported.
