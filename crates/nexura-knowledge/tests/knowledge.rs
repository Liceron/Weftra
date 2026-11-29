//! End-to-end tests over the public API with in-memory stores, SQLite FTS5 and the offline fakes.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{
    EmbedPurpose, EmbeddingModel, EmbeddingResult, ExecutionContext, Filter, NexuraError, Result, Tool, ToolContext, VectorStore,
};
use nexura_knowledge::{
    GenerationStatus, HeuristicReranker, IndexScope, InMemoryFullTextIndex, IngestRequest, KnowledgeBase, MarkdownChunker, RagPipeline, RagQuery,
    RerankFailurePolicy, Reranker, RetrievedItem, SearchKnowledgeTool, SearchRequest, SqliteFtsIndex, FixedWindowChunker, FullTextIndex,
    NO_EVIDENCE_ANSWER, SYSTEM_PROMPT,
};
use nexura_llm::fake::{FakeChatModel, FakeEmbeddings, Response};
use nexura_vectorstores::InMemoryVectorStore;
use serde_json::{json, Map, Value};

const WS: &str = "ws1";
const COL: &str = "docs";

fn ctx() -> ExecutionContext {
    ExecutionContext::new()
}

fn meta(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

struct Env {
    kb: Arc<KnowledgeBase>,
    store: Arc<InMemoryVectorStore>,
    fts: Arc<dyn FullTextIndex>,
}

fn env_with(fts: Arc<dyn FullTextIndex>, dims: usize) -> Env {
    let store = Arc::new(InMemoryVectorStore::new());
    let kb = Arc::new(KnowledgeBase::new(store.clone(), Arc::new(FakeEmbeddings::new(dims)), fts.clone()));
    Env { kb, store, fts }
}

fn env() -> Env {
    env_with(Arc::new(InMemoryFullTextIndex::new()), 64)
}

async fn seed(kb: &KnowledgeBase) {
    for (title, text, lang) in [
        ("rust.txt", "Rust is a systems programming language focused on safety and speed. Ownership and borrowing guarantee memory safety.", "en"),
        ("python.txt", "Python is a dynamic interpreted language popular for scripting and data science.", "en"),
        ("cuisine.txt", "La cuisine française utilise du beurre et de la crème pour les sauces.", "fr"),
    ] {
        kb.ingest(IngestRequest::new(WS, COL, title, text).with_metadata(meta(json!({"lang": lang}))), &ctx()).await.unwrap();
    }
}

async fn active_scope(e: &Env) -> (IndexScope, String) {
    let g = e.kb.active_generation(WS, COL).unwrap();
    (IndexScope::new(WS, COL, &g.generation_id), KnowledgeBase::vector_collection_name(WS, COL, &g.generation_id))
}

#[tokio::test]
async fn ingest_is_idempotent_and_versions_replacements() {
    let e = env();
    let req = || IngestRequest::new(WS, COL, "a.txt", "alpha beta gamma delta epsilon");
    let first = e.kb.ingest(req(), &ctx()).await.unwrap();
    assert!(!first.deduplicated && !first.replaced);
    assert!(first.document.document_id.starts_with("doc_") && first.document.document_id.len() == 16);
    assert_eq!(first.document.version, 1);
    let (scope, coll) = active_scope(&e).await;
    let n = e.store.count(&coll, None).await.unwrap();
    assert!(n >= 1);

    // same title + same content: nothing is re-indexed
    let again = e.kb.ingest(req(), &ctx()).await.unwrap();
    assert!(again.deduplicated && !again.replaced && !again.metadata_updated);
    assert_eq!(again.document.document_id, first.document.document_id);
    assert_eq!(e.store.count(&coll, None).await.unwrap(), n);
    assert_eq!(e.fts.count(&scope).await.unwrap(), n);

    // different title, same content: deduplicated against the existing document
    let twin = e.kb.ingest(IngestRequest::new(WS, COL, "b.txt", "alpha beta gamma delta epsilon"), &ctx()).await.unwrap();
    assert!(twin.deduplicated);
    assert_eq!(twin.document.document_id, first.document.document_id);
    assert_eq!(e.kb.list_documents(WS, COL).len(), 1);

    // same title, new content: replaced in place, stale chunks gone
    let long = "word ".repeat(400);
    let v2 = e.kb.ingest(IngestRequest::new(WS, COL, "a.txt", long.clone()), &ctx()).await.unwrap();
    assert!(v2.replaced && !v2.deduplicated);
    assert_eq!(v2.document.document_id, first.document.document_id);
    assert_eq!(v2.document.version, 2);
    assert_eq!(v2.document.created_at, first.document.created_at);
    assert_ne!(v2.document.content_hash, first.document.content_hash);
    let n2 = v2.document.chunk_count;
    assert!(n2 > 1);
    assert_eq!(e.store.count(&coll, None).await.unwrap(), n2);
    assert_eq!(e.fts.count(&scope).await.unwrap(), n2);
    assert_eq!(e.kb.active_generation(WS, COL).unwrap().record_count, n2);
    // old text no longer findable by keyword
    let hits = e.kb.search(&SearchRequest::new(WS, COL, "gamma").with_weights(0.0, 1.0), &ctx()).await.unwrap();
    assert!(hits.is_empty());
}

#[tokio::test]
async fn duplicate_with_new_metadata_updates_in_place_and_chunks_see_it() {
    let e = env();
    e.kb.ingest(IngestRequest::new(WS, COL, "a.txt", "alpha beta gamma").with_metadata(meta(json!({"lang": "en"}))), &ctx()).await.unwrap();
    let out = e
        .kb
        .ingest(IngestRequest::new(WS, COL, "a.txt", "alpha beta gamma").with_metadata(meta(json!({"lang": "de"}))).with_source_uri("file:///a.txt"), &ctx())
        .await
        .unwrap();
    assert!(out.deduplicated && out.metadata_updated);
    assert_eq!(out.document.metadata["lang"], "de");
    let hits = e.kb.search(&SearchRequest::new(WS, COL, "alpha").with_filter(Filter::eq("metadata.lang", "de")), &ctx()).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].citation.source_uri.as_deref(), Some("file:///a.txt"));
    // no metadata supplied keeps what is there and reports no change
    let keep = e.kb.ingest(IngestRequest::new(WS, COL, "a.txt", "alpha beta gamma"), &ctx()).await.unwrap();
    assert!(keep.deduplicated && !keep.metadata_updated);
}

#[tokio::test]
async fn delete_document_and_collection_remove_everything() {
    let e = env();
    seed(&e.kb).await;
    let docs = e.kb.list_documents(WS, COL);
    assert_eq!(docs.len(), 3);
    let (scope, coll) = active_scope(&e).await;
    let rust = docs.iter().find(|d| d.title == "rust.txt").unwrap();
    assert!(e.kb.delete_document(WS, &rust.document_id).await.unwrap());
    assert!(!e.kb.delete_document(WS, &rust.document_id).await.unwrap());
    assert!(!e.kb.delete_document("other-ws", &docs[0].document_id).await.unwrap());
    assert!(e.kb.search(&SearchRequest::new(WS, COL, "ownership borrowing"), &ctx()).await.unwrap().iter().all(|h| h.document_id != rust.document_id));
    assert_eq!(e.store.count(&coll, None).await.unwrap(), e.fts.count(&scope).await.unwrap());

    let mut deleted = e.kb.delete_collection(WS, COL).await.unwrap();
    deleted.sort();
    let mut expected: Vec<String> = docs.iter().filter(|d| d.document_id != rust.document_id).map(|d| d.document_id.clone()).collect();
    expected.sort();
    assert_eq!(deleted, expected);
    assert!(!e.store.collection_exists(&coll).await.unwrap());
    assert_eq!(e.fts.count(&scope).await.unwrap(), 0);
    assert!(e.kb.search(&SearchRequest::new(WS, COL, "rust"), &ctx()).await.unwrap().is_empty());
    assert!(e.kb.delete_collection(WS, COL).await.unwrap().is_empty());
}

#[tokio::test]
async fn hybrid_search_uses_both_rankers_and_citations_have_exact_offsets() {
    let e = env_with(Arc::new(SqliteFtsIndex::in_memory().await.unwrap()), 64);
    seed(&e.kb).await;
    let hits = e.kb.search(&SearchRequest::new(WS, COL, "ownership and borrowing in rust").with_top_k(3), &ctx()).await.unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].title, "rust.txt");
    assert_eq!(hits[0].matched_by, ["vector", "keyword"]);
    assert!((hits[0].score - 1.0).abs() < 1e-9, "rank 1 in both rankers scores 1.0, got {}", hits[0].score);
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
    for (i, h) in hits.iter().enumerate() {
        assert_eq!(h.citation.citation_id, format!("[{}]", i + 1));
        let doc = e.kb.get_document(WS, &h.document_id).unwrap();
        let slice: String = doc.text.chars().skip(h.citation.start_char).take(h.citation.end_char - h.citation.start_char).collect();
        assert_eq!(slice, h.text, "citation offsets must index the document text");
        assert_eq!(h.citation.title, doc.title);
        assert_eq!((h.citation.page_start, h.citation.page_end), (None, None));
    }
    assert!(!hits[0].highlights_cp.is_empty());
    let chunk = e.kb.get_chunk(WS, &hits[0].document_id, hits[0].chunk_index).await.unwrap().unwrap();
    assert_eq!(chunk.chunk_id, hits[0].chunk_id);
    assert!(e.kb.get_chunk(WS, &hits[0].document_id, 99).await.unwrap().is_none());
}

#[tokio::test]
async fn weights_top_k_min_score_and_empty_queries() {
    let e = env();
    seed(&e.kb).await;
    // keyword-only: only chunks sharing a term match, matched_by says so
    let kw = e.kb.search(&SearchRequest::new(WS, COL, "python").with_weights(0.0, 1.0), &ctx()).await.unwrap();
    assert_eq!(kw.len(), 1);
    assert_eq!(kw[0].matched_by, ["keyword"]);
    assert!(kw[0].vector_rank.is_none() && kw[0].keyword_rank == Some(1));
    // vector-only
    let vec_only = e.kb.search(&SearchRequest::new(WS, COL, "python scripting data").with_weights(1.0, 0.0), &ctx()).await.unwrap();
    assert!(vec_only.iter().all(|h| h.keyword_rank.is_none() && h.matched_by == ["vector"]));
    assert_eq!(vec_only[0].title, "python.txt");
    // top_k limits; zero is clamped to one
    assert_eq!(e.kb.search(&SearchRequest::new(WS, COL, "language").with_top_k(1), &ctx()).await.unwrap().len(), 1);
    assert_eq!(e.kb.search(&SearchRequest::new(WS, COL, "language").with_top_k(0), &ctx()).await.unwrap().len(), 1);
    // min_score filters weaker hits: only rank-1-in-both survives 0.99
    let strict = e.kb.search(&SearchRequest::new(WS, COL, "language").with_min_score(0.99), &ctx()).await.unwrap();
    assert!(strict.iter().all(|h| h.score >= 0.99));
    // punctuation-only query, unknown collection
    assert!(e.kb.search(&SearchRequest::new(WS, COL, "?!. ,"), &ctx()).await.unwrap().is_empty());
    assert!(e.kb.search(&SearchRequest::new(WS, "nope", "rust"), &ctx()).await.unwrap().is_empty());
    // workspace isolation
    assert!(e.kb.search(&SearchRequest::new("ws2", COL, "rust"), &ctx()).await.unwrap().is_empty());
}

#[tokio::test]
async fn filters_apply_to_both_rankers() {
    let e = env();
    seed(&e.kb).await;
    let q = SearchRequest::new(WS, COL, "language").with_top_k(10);
    let all = e.kb.search(&q.clone(), &ctx()).await.unwrap();
    assert!(all.iter().any(|h| h.title == "python.txt") && all.iter().any(|h| h.title == "rust.txt"));

    let fr = e.kb.search(&q.clone().with_filter(Filter::eq("metadata.lang", "fr")), &ctx()).await.unwrap();
    assert!(fr.iter().all(|h| h.title == "cuisine.txt"));
    let en_only = e.kb.search(&q.clone().with_filter(Filter::eq("metadata.lang", "en")), &ctx()).await.unwrap();
    assert!(!en_only.is_empty() && en_only.iter().all(|h| h.title != "cuisine.txt"));

    let py_id = e.kb.list_documents(WS, COL).into_iter().find(|d| d.title == "python.txt").unwrap().document_id;
    let one = e.kb.search(&q.clone().with_filter(Filter::eq("document_id", py_id.as_str())), &ctx()).await.unwrap();
    assert!(!one.is_empty() && one.iter().all(|h| h.document_id == py_id));
    // keyword-only path is filtered too
    let kw = e.kb.search(&q.clone().with_weights(0.0, 1.0).with_filter(Filter::eq("document_id", py_id.as_str())), &ctx()).await.unwrap();
    assert!(kw.iter().all(|h| h.document_id == py_id));
    // combinators and a filter that excludes everything
    let none = e.kb.search(&q.clone().with_filter(Filter::and(vec![Filter::eq("metadata.lang", "en"), Filter::eq("title", "cuisine.txt")])), &ctx()).await.unwrap();
    assert!(none.is_empty());
    let either = e.kb.search(&q.with_filter(Filter::or(vec![Filter::eq("metadata.lang", "fr"), Filter::eq("title", "rust.txt")])), &ctx()).await.unwrap();
    assert!(either.iter().all(|h| h.title == "cuisine.txt" || h.title == "rust.txt"));
}

#[tokio::test]
async fn markdown_headings_are_stored_and_filterable() {
    let e = env();
    e.kb.set_chunker(Arc::new(MarkdownChunker::new(200, 0).unwrap()));
    let md = "intro paragraph about widgets\n# Install\nrun the installer widget\n## Linux\nuse apt install widget\n# Usage\ncall the widget api\n";
    let out = e.kb.ingest(IngestRequest::new(WS, COL, "guide.md", md).with_mime_type("text/markdown"), &ctx()).await.unwrap();
    assert_eq!(out.document.chunk_count, 4);
    let hits = e.kb.search(&SearchRequest::new(WS, COL, "widget").with_top_k(10).with_filter(Filter::Contains { field: "headings".into(), value: json!("Linux") }), &ctx()).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].metadata["headings"], json!(["Install", "Linux"]));
    let intro = e.kb.search(&SearchRequest::new(WS, COL, "widgets").with_filter(Filter::Contains { field: "headings".into(), value: json!("Introduction") }), &ctx()).await.unwrap();
    assert_eq!(intro.len(), 1);
}

struct NamedEmbeddings {
    inner: FakeEmbeddings,
    id: &'static str,
    fail: bool,
}

#[async_trait]
impl EmbeddingModel for NamedEmbeddings {
    fn model_id(&self) -> &str {
        self.id
    }
    fn dimensions(&self) -> Option<usize> {
        self.inner.dimensions()
    }
    async fn embed(&self, texts: &[String], p: EmbedPurpose, c: &ExecutionContext) -> Result<EmbeddingResult> {
        if self.fail {
            return Err(NexuraError::Other("embedder down".into()));
        }
        self.inner.embed(texts, p, c).await
    }
}

#[tokio::test]
async fn lineage_mismatch_blocks_until_reindex_then_generation_switches() {
    let e = env();
    seed(&e.kb).await;
    let g1 = e.kb.active_generation(WS, COL).unwrap();
    assert!(g1.generation_id.starts_with("gen_1_lin_"));
    assert_eq!(g1.status, GenerationStatus::Active);
    let old_coll = KnowledgeBase::vector_collection_name(WS, COL, &g1.generation_id);
    let old_scope = IndexScope::new(WS, COL, &g1.generation_id);

    e.kb.set_embedder(Arc::new(NamedEmbeddings { inner: FakeEmbeddings::new(32), id: "model-b", fail: false }));
    let err = e.kb.search(&SearchRequest::new(WS, COL, "rust"), &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("EMBEDDING_LINEAGE_MISMATCH"));
    let err = e.kb.ingest(IngestRequest::new(WS, COL, "x.txt", "more text"), &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("EMBEDDING_LINEAGE_MISMATCH"));

    let g2 = e.kb.reindex(WS, COL, &ctx()).await.unwrap();
    assert!(g2.generation_id.starts_with("gen_2_"));
    assert_eq!(g2.status, GenerationStatus::Active);
    assert_eq!(g2.dimensions, 32);
    assert_eq!(g2.lineage.model_name, "model-b");
    assert_eq!(e.kb.active_generation(WS, COL).unwrap().generation_id, g2.generation_id);
    let gens = e.kb.generations(WS, COL);
    assert_eq!(gens.iter().filter(|g| g.status == GenerationStatus::Active).count(), 1);
    assert_eq!(gens[0].status, GenerationStatus::Dropped);
    // old data is gone, new data serves searches
    assert!(!e.store.collection_exists(&old_coll).await.unwrap());
    assert_eq!(e.fts.count(&old_scope).await.unwrap(), 0);
    let hits = e.kb.search(&SearchRequest::new(WS, COL, "ownership borrowing rust"), &ctx()).await.unwrap();
    assert_eq!(hits[0].title, "rust.txt");
    assert_eq!(e.kb.list_documents(WS, COL).len(), 3);
    assert!(e.kb.ingest(IngestRequest::new(WS, COL, "x.txt", "more text"), &ctx()).await.is_ok());
    assert!(e.kb.reindex(WS, "missing", &ctx()).await.is_err());
}

#[tokio::test]
async fn failed_reindex_keeps_old_generation_active_and_cleans_up() {
    let e = env();
    seed(&e.kb).await;
    let g1 = e.kb.active_generation(WS, COL).unwrap();
    let names_before = e.store.collection_names();
    e.kb.set_embedder(Arc::new(NamedEmbeddings { inner: FakeEmbeddings::new(64), id: "fake-embedding", fail: true }));
    // same model id (so lineage matches) but the model starts failing: reindex re-embeds chunks
    // from a different chunker so nothing is served from the cache
    e.kb.set_chunker(Arc::new(FixedWindowChunker::new(40, 5).unwrap()));
    let err = e.kb.reindex(WS, COL, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("embedder down"));
    let active = e.kb.active_generation(WS, COL).unwrap();
    assert_eq!(active.generation_id, g1.generation_id);
    assert_eq!(active.status, GenerationStatus::Active);
    let gens = e.kb.generations(WS, COL);
    assert_eq!(gens.len(), 2);
    assert_eq!(gens[1].status, GenerationStatus::Dropped);
    let mut names_after = e.store.collection_names();
    names_after.sort();
    let mut names_before = names_before;
    names_before.sort();
    assert_eq!(names_after, names_before, "half-built generation must be removed");
    // search still serves the old generation
    e.kb.set_embedder(Arc::new(FakeEmbeddings::new(64)));
    assert!(!e.kb.search(&SearchRequest::new(WS, COL, "rust ownership"), &ctx()).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn searches_during_reindex_never_see_a_missing_index() {
    let e = env();
    for i in 0..6 {
        e.kb.ingest(IngestRequest::new(WS, COL, format!("d{i}.txt"), format!("common topic number {i} with some filler text to chunk ").repeat(8)), &ctx()).await.unwrap();
    }
    e.kb.set_chunker(Arc::new(FixedWindowChunker::new(60, 10).unwrap()));
    let kb = e.kb.clone();
    let searcher = tokio::spawn(async move {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..60 {
            let hits = kb.search(&SearchRequest::new(WS, COL, "common topic"), &ExecutionContext::new()).await.unwrap();
            assert!(!hits.is_empty(), "active generation must always serve");
            seen.insert(kb.active_generation(WS, COL).unwrap().generation_id);
            tokio::task::yield_now().await;
        }
        seen
    });
    let g2 = e.kb.reindex(WS, COL, &ctx()).await.unwrap();
    let seen = searcher.await.unwrap();
    assert!(g2.generation_id.starts_with("gen_2_"));
    assert!(seen.iter().all(|g| g.starts_with("gen_")));
}

#[tokio::test]
async fn limits_and_validation() {
    let e = env();
    let small = KnowledgeBase::new(e.store.clone(), Arc::new(FakeEmbeddings::new(16)), Arc::new(InMemoryFullTextIndex::new())).with_limits(nexura_knowledge::KnowledgeLimits {
        max_file_bytes: 50,
        max_workspace_bytes: 150,
        max_metadata_bytes: 20,
        ..Default::default()
    });
    let err = |r: Result<nexura_knowledge::IngestOutcome>| r.unwrap_err().to_string();
    assert!(err(small.ingest(IngestRequest::new(WS, COL, "big", "x".repeat(60)), &ctx()).await).contains("OVERSIZED_DOCUMENT"));
    assert!(err(small.ingest(IngestRequest::new(WS, COL, "e", "   \n"), &ctx()).await).contains("EMPTY_DOCUMENT"));
    assert!(err(small.ingest(IngestRequest::new(WS, COL, "m", "text").with_metadata(meta(json!({"k": "x".repeat(30)}))), &ctx()).await).contains("METADATA_TOO_LARGE"));
    assert!(err(small.ingest(IngestRequest::new("", COL, "t", "text"), &ctx()).await).contains("INVALID_COLLECTION_ID"));
    assert!(err(small.ingest(IngestRequest::new(WS, "c".repeat(513), "t", "text"), &ctx()).await).contains("INVALID_COLLECTION_ID"));
    assert!(err(small.ingest(IngestRequest::new(WS, COL, " ", "text"), &ctx()).await).contains("INVALID_TITLE"));
    for i in 0..3 {
        small.ingest(IngestRequest::new(WS, COL, format!("n{i}"), format!("{i}").repeat(40)), &ctx()).await.unwrap();
    }
    assert!(err(small.ingest(IngestRequest::new(WS, COL, "over", "z".repeat(45)), &ctx()).await).contains("WORKSPACE_QUOTA_EXCEEDED"));
    // replacing credits the old size, so a same-size replacement fits
    small.ingest(IngestRequest::new(WS, COL, "n0", "q".repeat(40)), &ctx()).await.unwrap();
    assert!(small.workspace_usage(WS) > 0 && small.has_documents(WS));
    assert_eq!(small.purge_workspace(WS).await.unwrap(), 3);
    assert!(!small.has_documents(WS));
    // oversized top_k is clamped
    let lim = small.limits().max_top_k;
    assert_eq!(lim, 50);
}

#[tokio::test]
async fn embeds_in_batches_and_reuses_cached_vectors() {
    let store = Arc::new(InMemoryVectorStore::new());
    let emb = Arc::new(FakeEmbeddings::new(16));
    let kb = KnowledgeBase::new(store, emb.clone(), Arc::new(InMemoryFullTextIndex::new()))
        .with_chunker(Arc::new(FixedWindowChunker::new(10, 0).unwrap()))
        .with_limits(nexura_knowledge::KnowledgeLimits { embed_batch_size: 4, ..Default::default() });
    // 10 distinct chunks (letters) -> batches of 4, 4, 2
    let text: String = ('a'..='j').map(|c| c.to_string().repeat(10)).collect();
    kb.ingest(IngestRequest::new(WS, COL, "t", text.clone()), &ctx()).await.unwrap();
    let sizes: Vec<usize> = emb.calls().iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![4, 4, 2]);
    // reindex with identical config: every vector comes from the cache
    kb.reindex(WS, COL, &ctx()).await.unwrap();
    assert_eq!(emb.calls().len(), 3);
    // duplicate chunk texts inside one document are embedded once
    kb.ingest(IngestRequest::new(WS, COL, "dup", "zzzzzzzzzz".repeat(3)), &ctx()).await.unwrap();
    assert_eq!(emb.calls().last().unwrap().len(), 1);
}

#[tokio::test]
async fn ingest_loader_reads_files_with_nexura_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "tokio is an async runtime for rust").unwrap();
    let e = env();
    let outs = e.kb.ingest_loader(WS, COL, &nexura_text::TextLoader::new(&path), &ctx()).await.unwrap();
    assert_eq!(outs.len(), 1);
    assert_eq!(outs[0].document.title, "notes.txt");
    assert_eq!(outs[0].document.source_uri.as_deref(), Some(path.to_str().unwrap()));
    let hits = e.kb.search(&SearchRequest::new(WS, COL, "tokio runtime"), &ctx()).await.unwrap();
    assert_eq!(hits[0].title, "notes.txt");
}

// ---- RAG ---------------------------------------------------------------------------------

fn rag(e: &Env, chat: Arc<FakeChatModel>) -> RagPipeline {
    RagPipeline::new(e.kb.clone()).with_chat_model(chat)
}

#[tokio::test]
async fn rag_end_to_end_with_fake_models() {
    let e = env();
    seed(&e.kb).await;
    let chat = Arc::new(FakeChatModel::new(vec![Response::text("Rust guarantees memory safety through ownership [1]. See also [7].").with_tokens(50, 12)]));
    let pipe = rag(&e, chat.clone());
    let out = pipe.answer(&RagQuery::new(WS, COL, "How does rust guarantee memory safety?"), &ctx()).await.unwrap();
    assert!(out.answer.starts_with("Rust guarantees"));
    assert!(out.context.has_sufficient_evidence);
    assert_eq!(out.context.citations[0].origin, "rust.txt");
    assert_eq!(out.cited, ["[1]"]);
    assert_eq!(out.unknown_citations, ["[7]"]);
    assert!(out.usage.as_ref().and_then(|u| u.total_tokens.or(u.prompt_tokens)).is_some());
    assert!(out.rewritten_query.is_none());

    let req = chat.last_request().unwrap();
    assert_eq!(req.messages.len(), 2);
    assert_eq!(req.messages[0].text(), SYSTEM_PROMPT);
    let user = req.messages[1].text();
    assert!(user.starts_with("=== Reference Sources & Evidence ===\n"));
    assert!(user.contains("[1] Source: rust.txt\nContent: Rust is a systems programming language"));
    assert!(user.ends_with("Question: How does rust guarantee memory safety?\nAnswer:"));
}

#[tokio::test]
async fn rag_without_evidence_skips_the_model() {
    let e = env();
    seed(&e.kb).await;
    let chat = Arc::new(FakeChatModel::new(Vec::<Response>::new()));
    let pipe = rag(&e, chat.clone());
    let out = pipe.answer(&RagQuery::new(WS, COL, "zzzzqqqq"), &ctx()).await.unwrap();
    assert_eq!(out.answer, NO_EVIDENCE_ANSWER);
    assert_eq!(out.context.formatted_context, "No relevant source documents were retrieved.");
    assert!(!out.context.has_sufficient_evidence);
    assert_eq!(chat.call_count(), 0);
    // empty collection too
    let out = pipe.answer(&RagQuery::new(WS, "empty", "rust"), &ctx()).await.unwrap();
    assert_eq!(out.answer, NO_EVIDENCE_ANSWER);
}

#[tokio::test]
async fn rag_extractive_answer_without_chat_model() {
    let e = env();
    seed(&e.kb).await;
    let out = RagPipeline::new(e.kb.clone()).answer(&RagQuery::new(WS, COL, "python scripting"), &ctx()).await.unwrap();
    assert!(out.answer.starts_with("According to python.txt, Python is a dynamic"));
    assert!(out.answer.ends_with("[1]"));
    assert_eq!(out.cited, ["[1]"]);
}

#[tokio::test]
async fn rag_query_rewrite_drives_retrieval_but_answer_uses_original_question() {
    let e = env();
    seed(&e.kb).await;
    let rewriter = Arc::new(FakeChatModel::new(vec![Response::text("\"python scripting data science\"")]));
    let chat = Arc::new(FakeChatModel::new(vec![Response::text("It is for scripting [1].")]));
    let pipe = rag(&e, chat.clone()).with_query_rewriter(rewriter.clone());
    let out = pipe.answer(&RagQuery::new(WS, COL, "what is it good for?"), &ctx()).await.unwrap();
    assert_eq!(out.rewritten_query.as_deref(), Some("python scripting data science"));
    assert_eq!(out.context.citations[0].origin, "python.txt");
    assert_eq!(rewriter.last_request().unwrap().messages[1].text(), "what is it good for?");
    assert!(chat.last_request().unwrap().messages[1].text().ends_with("Question: what is it good for?\nAnswer:"));

    // a failing rewriter never blocks retrieval
    let broken = Arc::new(FakeChatModel::new(vec![Response::server_error(500)]));
    let chat2 = Arc::new(FakeChatModel::new(vec![Response::text("ok [1]")]));
    let pipe = rag(&e, chat2).with_query_rewriter(broken);
    let out = pipe.answer(&RagQuery::new(WS, COL, "python scripting"), &ctx()).await.unwrap();
    assert!(out.rewritten_query.is_none() && out.context.has_sufficient_evidence);
}

struct ReverseReranker;

#[async_trait]
impl Reranker for ReverseReranker {
    async fn rerank(&self, _q: &str, mut items: Vec<RetrievedItem>, _c: &ExecutionContext) -> Result<Vec<RetrievedItem>> {
        items.reverse();
        Ok(items)
    }
}

struct FailingReranker;

#[async_trait]
impl Reranker for FailingReranker {
    async fn rerank(&self, _q: &str, _items: Vec<RetrievedItem>, _c: &ExecutionContext) -> Result<Vec<RetrievedItem>> {
        Err(NexuraError::Other("cross-encoder offline".into()))
    }
}

#[tokio::test]
async fn rag_rerank_hook_failure_policy_and_budget() {
    let e = env();
    seed(&e.kb).await;
    let mut q = RagQuery::new(WS, COL, "language");
    q.top_k = 2;
    let plain = RagPipeline::new(e.kb.clone()).retrieve(&q, &ctx()).await.unwrap().0;
    q.rerank = true;
    let reversed = RagPipeline::new(e.kb.clone()).with_reranker(Arc::new(ReverseReranker)).retrieve(&q, &ctx()).await.unwrap().0;
    assert_eq!(plain.items.len(), 2);
    assert_eq!(reversed.items.len(), 2);
    assert_ne!(reversed.items[0].chunk_id, plain.items[0].chunk_id);
    // rerank=false does not call the reranker
    q.rerank = false;
    let skipped = RagPipeline::new(e.kb.clone()).with_reranker(Arc::new(ReverseReranker)).retrieve(&q, &ctx()).await.unwrap().0;
    assert_eq!(skipped.items[0].chunk_id, plain.items[0].chunk_id);

    q.rerank = true;
    let fallback = RagPipeline::new(e.kb.clone()).with_reranker(Arc::new(FailingReranker)).retrieve(&q, &ctx()).await.unwrap().0;
    assert_eq!(fallback.items.len(), 2);
    let raised = RagPipeline::new(e.kb.clone()).with_reranker(Arc::new(FailingReranker)).with_rerank_failure_policy(RerankFailurePolicy::Raise).retrieve(&q, &ctx()).await;
    assert!(raised.unwrap_err().to_string().contains("RERANKER_FAILURE"));

    // heuristic reranker keeps scores in 0..=1 and records the boost
    let heur = RagPipeline::new(e.kb.clone()).with_reranker(Arc::new(HeuristicReranker::default())).retrieve(&q, &ctx()).await.unwrap().0;
    assert!(heur.items.iter().all(|i| i.rerank_score.is_some() && (0.0..=1.0).contains(&i.score)));

    // token budget: a tight budget truncates later items, an impossible one errors
    let mut budget = RagQuery::new(WS, COL, "language");
    budget.top_k = 3;
    let full = RagPipeline::new(e.kb.clone()).retrieve(&budget, &ctx()).await.unwrap().0;
    assert!(full.items.len() >= 2 && !full.truncated);
    budget.max_context_tokens = full.total_tokens - 1;
    let tight = RagPipeline::new(e.kb.clone()).retrieve(&budget, &ctx()).await.unwrap().0;
    assert!(tight.truncated && tight.items.len() < full.items.len());
    assert!(tight.total_tokens <= budget.max_context_tokens);
    budget.max_context_tokens = 3;
    let err = RagPipeline::new(e.kb.clone()).retrieve(&budget, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("CONTEXT_BUDGET_EXCEEDED"));

    // allowed documents and score threshold gate the context
    let py = e.kb.list_documents(WS, COL).into_iter().find(|d| d.title == "python.txt").unwrap().document_id;
    let mut gated = RagQuery::new(WS, COL, "language");
    gated.allowed_document_ids = Some(vec![py.clone()]);
    let ctxd = RagPipeline::new(e.kb.clone()).retrieve(&gated, &ctx()).await.unwrap().0;
    assert!(ctxd.items.iter().all(|i| i.document_id == py));
    gated.min_score_threshold = 2.0;
    assert!(!RagPipeline::new(e.kb.clone()).retrieve(&gated, &ctx()).await.unwrap().0.has_sufficient_evidence);
}

#[tokio::test]
async fn search_knowledge_tool_output_shape() {
    let e = env();
    seed(&e.kb).await;
    let tool = SearchKnowledgeTool::new(e.kb.clone(), WS, COL).with_top_k(2);
    let spec = tool.spec();
    assert_eq!(spec.name, "search_knowledge");
    assert_eq!(spec.parameters["required"], json!(["query"]));
    assert_eq!(tool.tags(), vec![format!("knowledge:{COL}")]);
    assert!(!tool.side_effecting());

    let out = tool.call(json!({"query": "ownership and borrowing"}), &ToolContext::default()).await.unwrap();
    assert!(!out.is_error);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v, out.value.clone().unwrap());
    let citations = v["citations"].as_array().unwrap();
    assert!(!citations.is_empty() && citations.len() <= 2);
    let c = &citations[0];
    for k in ["citation_id", "document_id", "title", "chunk_index", "chunk_id", "start_char", "end_char", "source_uri", "page_start", "page_end"] {
        assert!(c.get(k).is_some(), "citation misses {k}");
    }
    assert_eq!(c["citation_id"], "[1]");
    assert_eq!(c["title"], "rust.txt");
    assert!(c["page_start"].is_null());
    let context = v["context"].as_str().unwrap();
    assert!(context.starts_with("[1] rust.txt: Rust is a systems programming language"));
    assert_eq!(context.matches("\n\n").count(), citations.len() - 1);

    // top_k argument is honoured; bad arguments are validation errors
    let one = tool.call(json!({"query": "language", "top_k": 1}), &ToolContext::default()).await.unwrap();
    assert_eq!(one.value.unwrap()["citations"].as_array().unwrap().len(), 1);
    for bad in [json!({}), json!({"query": "  "}), json!({"query": "x", "top_k": 0}), json!({"query": 5})] {
        assert!(matches!(tool.call(bad, &ToolContext::default()).await, Err(NexuraError::ToolValidation { .. })));
    }
    // no match: empty context and citations
    let none = tool.call(json!({"query": "zzzzqqqq"}), &ToolContext::default()).await.unwrap();
    assert_eq!(none.value.unwrap(), json!({"context": "", "citations": []}));
}

// ---- bounded embedding concurrency -------------------------------------------------------

/// Wraps [`FakeEmbeddings`]: earlier calls sleep longer (so later batches finish first), texts
/// starting with `fail` fail their call (with the text in the message), and the peak number of
/// calls in flight is recorded.
struct SlowEmbeddings {
    inner: FakeEmbeddings,
    issued: std::sync::atomic::AtomicU64,
    in_flight: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

impl SlowEmbeddings {
    fn new() -> Arc<Self> {
        Arc::new(Self { inner: FakeEmbeddings::new(16), issued: 0.into(), in_flight: 0.into(), peak: 0.into() })
    }
    fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl EmbeddingModel for SlowEmbeddings {
    fn model_id(&self) -> &str {
        "slow-fake"
    }
    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        use std::sync::atomic::Ordering::SeqCst;
        let n = self.issued.fetch_add(1, SeqCst);
        let now = self.in_flight.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(now, SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(80u64.saturating_sub(n * 10))).await;
        self.in_flight.fetch_sub(1, SeqCst);
        if let Some(bad) = texts.iter().find(|t| t.starts_with("fail")) {
            return Err(NexuraError::Other(format!("embed failed at {bad}")));
        }
        self.inner.embed(texts, purpose, ctx).await
    }
}

fn slow_kb(emb: Arc<SlowEmbeddings>) -> KnowledgeBase {
    KnowledgeBase::new(Arc::new(InMemoryVectorStore::new()), emb, Arc::new(InMemoryFullTextIndex::new()))
        .with_chunker(Arc::new(FixedWindowChunker::new(10, 0).unwrap()))
        .with_limits(nexura_knowledge::KnowledgeLimits { embed_batch_size: 2, ..Default::default() })
}

#[tokio::test]
async fn embed_batches_run_concurrently_and_keep_vectors_on_their_chunks() {
    let emb = SlowEmbeddings::new();
    let kb = slow_kb(emb.clone());
    // 10 distinct chunks -> 5 batches of 2
    let text: String = ('a'..='j').map(|c| c.to_string().repeat(10)).collect();
    kb.ingest(IngestRequest::new(WS, COL, "t", text), &ctx()).await.unwrap();
    let sizes: Vec<usize> = emb.inner.calls().iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![2, 2, 2, 2, 2]);
    assert_eq!(emb.peak(), 4);
    // every chunk got its own vector: a vector-only search for a chunk's text finds that chunk first
    for c in 'a'..='j' {
        let q = c.to_string().repeat(10);
        let hits = kb.search(&SearchRequest::new(WS, COL, q.clone()).with_weights(1.0, 0.0), &ctx()).await.unwrap();
        assert_eq!(hits[0].text, q);
    }

    let emb = SlowEmbeddings::new();
    let kb = slow_kb(emb.clone()).with_embed_concurrency(1);
    kb.ingest(IngestRequest::new(WS, COL, "t", "aaaaaaaaaabbbbbbbbbbcccccccccc"), &ctx()).await.unwrap();
    assert_eq!(emb.peak(), 1);
}

#[tokio::test]
async fn first_failing_embed_batch_in_input_order_wins() {
    let emb = SlowEmbeddings::new();
    let kb = slow_kb(emb.clone()).with_limits(nexura_knowledge::KnowledgeLimits { embed_batch_size: 1, ..Default::default() });
    // batch 3 fails first (shorter sleep), but batch 1 comes first in the input
    let text = format!("{}{}{}{}", "a".repeat(10), "fail1xxxxx", "c".repeat(10), "fail3xxxxx");
    let err = kb.ingest(IngestRequest::new(WS, COL, "t", text), &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("fail1"), "{err}");
}
