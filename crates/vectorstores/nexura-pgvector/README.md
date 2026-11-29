# nexura-pgvector

**PostgreSQL + pgvector** connector implementing `nexura_core::VectorStore`, built on `sqlx`.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_pgvector::{IndexKind, PgVectorConfig, PgVectorStore};

# async fn demo() -> nexura_core::Result<()> {
let store = PgVectorStore::new(
    PgVectorConfig::new("postgres://user:pass@localhost/db").with_index(IndexKind::hnsw()), // index is optional
);
// or PgVectorStore::from_env()  (PGVECTOR_URL, falling back to DATABASE_URL)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Storage

* `CREATE EXTENSION IF NOT EXISTS vector`; a registry table `nexura_vector_collections(name, table_name, dimensions, metric, created_at)` records dimensions and metric so dimension checks work across processes.
* One table per collection: `id text PRIMARY KEY, embedding vector(dims), text text, metadata jsonb, created_at timestamptz`.
* Table names are `nx_vec_<sanitized name>_<sha256 prefix>`, always double-quoted; raw collection names are never interpolated (they are bind parameters in the registry).
* Upsert is a multi-row `INSERT ... ON CONFLICT (id) DO UPDATE` in one transaction (duplicate ids in a call: last wins).
* **ANN index**: Nexura's Python adapter creates none (spec 05 note). Here it is opt-in: `IndexKind::Hnsw { m, ef_construction }` or `IndexKind::IvfFlat { lists }` (opclass chosen from the metric; limited to 2000 dimensions by pgvector). Default `IndexKind::None` = exact scan.

## Search, scores, filters

Operators `<=>` / `<#>` / `<->` used directly in `ORDER BY` (index friendly). Scores (higher is better): cosine `1 - d`, dot `-d` (pgvector returns negative inner product), euclidean `1 / (1 + d)`.

`Filter` becomes a SQL expression over `metadata` (`jsonb`), with every value a bound parameter: `Eq/Ne/In/Nin` via jsonb equality, numeric comparisons guarded by `CASE WHEN jsonb_typeof(..) = 'number'`, `Exists`, `Contains` (array element or substring), `And/Or/Not`. Nested fields `a.b` use `metadata #> '{a,b}'`. Leaves are two-valued so negations match `Filter::matches` for missing fields. Empty field names / path segments and non-finite numbers are `Validation` errors.

## Verified vs not

Unit-tested without a server: SQL text and bind parameters for every operation, every filter operator, identifier quoting/hashing, score conversion, DDL (incl. index), vector text parsing, row parsing, error classification, offline validation. **Not verified against a live PostgreSQL**: run `NEXURA_TEST_POSTGRES_URL=postgres://... cargo test -p nexura-pgvector -- --ignored` (`live_conformance`, `live_conformance_hnsw`, using `nexura_vectorstores::conformance::run_conformance`; needs an account allowed to `CREATE EXTENSION vector`). Text parameters are cast in SQL (`$n::vector`, `$n::jsonb`) rather than using the `pgvector` crate.

Known gaps: schema-qualified tables (uses the connection's `search_path`), jsonb cannot hold `\u0000` in strings (server error), `delete` returns rows actually removed.
