# nexura-vectorstores

Backend-agnostic vector-store layer for the Nexura Rust framework. It depends only on
`nexura-core` (the `VectorStore`, `EmbeddingModel` and `Filter` contracts); concrete backends
live in `crates/vectorstores/*`.

```rust
use std::sync::Arc;
use nexura_core::{Document, ExecutionContext};
use nexura_vectorstores::{AddOptions, InMemoryVectorStore, VectorStoreIndex};

# async fn demo(embedder: Arc<dyn nexura_core::EmbeddingModel>) -> nexura_core::Result<()> {
let ctx = ExecutionContext::new();
let index = VectorStoreIndex::new(Arc::new(InMemoryVectorStore::new()), embedder, "docs");
index.add_documents(vec![Document::new("hello world")], AddOptions::default(), &ctx).await?;
let hits = index.similarity_search("hello", 3, None, &ctx).await?;
# Ok(()) }
```

## Features

- `InMemoryVectorStore`: all three metrics, `Filter::matches` filtering, collections, JSON
  persistence (`save_to_file` / `load_from_file`, `to_json` / `from_json`).
- `VectorStoreIndex`: `add_documents` (explicit ids, document ids, random uuid4, or deterministic
  uuid5 from a `source_id`; batched embed + upsert), `add_texts`, `similarity_search`,
  `similarity_search_with_score`, `similarity_search_by_vector`, `max_marginal_relevance_search`
  (`k`, `fetch_k`, `lambda_mult`), `delete`, `get_by_ids`. The collection is created lazily once
  the embedding dimension is known.
- Retrievers (`Retriever` trait): `VectorStoreRetriever` (similarity, MMR, score threshold),
  `BM25Retriever` (Okapi BM25, Lucene idf, `k1`/`b`, Unicode lowercase tokenizer),
  `EnsembleRetriever` (weighted RRF, `rrf_k = 60`, same formula as Python `knowledge/hybrid.py`),
  `MultiQueryRetriever` + `dedupe_documents`, `ContextualCompressionRetriever` with the
  `DocumentCompressor` / `Reranker` hooks.
- `conformance::run_conformance(Arc<dyn VectorStore>)`: contract suite usable by every backend
  crate (idempotent ensure, replace semantics, ordering per metric, every filter op vs the
  reference semantics, get/delete/count, dimension errors, top_k and min_score bounds).
- `conformance::run_conformance_with(store, ConformanceOptions)`: same suite for stores that lack
  some filter capabilities. `ConformanceOptions` has four flags, all `true` by default:
  `nested_metadata_filters` (dotted paths such as `meta.score`), `exists_filter` (`Filter::Exists`),
  `contains_on_metadata` (`Filter::Contains` on metadata fields) and `null_metadata_values` (a
  filter on a key stored as `null`). A flag set to `false` skips exactly the cases that need it,
  and the skipped labels are printed to stderr. Other errors still fail the run. The Chroma live
  test turns all four off, because Chroma cannot express those filters.

## Verified vs not

Verified by unit tests: everything above, with the conformance suite passing against the
in-memory store and a negative test proving it detects a broken store. Not verified: nothing
here touches the network. `SimilarityScoreThreshold` compares raw store scores (cosine, dot or
`1/(1+d)`), not normalised relevance scores.
