# nexura-elastic

**Elasticsearch and OpenSearch** kNN connector implementing `nexura_core::VectorStore`, one client with two
dialects. All I/O goes through `nexura_core::http::HttpTransport`, so it is fully testable with `MockTransport`.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_elastic::{Dialect, ElasticAuth, ElasticConfig, ElasticStore};

# async fn demo() -> nexura_core::Result<()> {
let es = ElasticStore::new(ElasticConfig::elasticsearch("https://es:9200").with_auth(ElasticAuth::api_key_pair("id", "key")));
let os = ElasticStore::new(ElasticConfig::opensearch("https://os:9200").with_auth(ElasticAuth::Basic { username: "admin".into(), password: "...".into() }));
// or ElasticStore::from_env(Dialect::Elasticsearch | Dialect::OpenSearch)
es.ensure_collection(&CollectionConfig::new("docs", 3)).await?; // index "docs" (lowercase names only)
es.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = es.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Wire format

| Operation | Elasticsearch | OpenSearch |
|---|---|---|
| exists / delete index | `HEAD` / `DELETE /{index}` | same |
| create index | `PUT /{index}`, `vector: dense_vector{dims,index:true,similarity,index_options.hnsw}` | `PUT /{index}`, `settings {"index.knn":true}`, `vector: knn_vector{dimension, method{hnsw, engine, space_type}}` |
| similarity | `cosine`, `l2_norm`, `max_inner_product` (for Dot) | `cosinesimil`, `l2`, `innerproduct` |
| upsert / delete | `POST /_bulk?refresh=wait_for` NDJSON (`application/x-ndjson`), `index` / `delete` actions | same |
| search | `POST /{index}/_search {size, knn:{field,query_vector,k,num_candidates,filter}}` | `{size, query:{knn:{vector:{vector,k,filter}}}}` |
| get | `POST /{index}/_mget {ids}` (falls back to `fields:["vector"]` when vectors are not in `_source`) | same |
| count | `POST /{index}/_count {query}` | same |

* **Index layout**: `vector`, `text` (stored only), `metadata` object with dynamic templates: strings -> `keyword`
  (`ignore_above` 1024), long/double -> `double` (so `2020` and `2019.5` share a field). `null` metadata round-trips via `_source`.
  Index names must be valid (lowercase, no spaces or `\ / * ? " < > | , # :`, not starting with `- _ +`), else a validation error.
* **Auth** (`ElasticAuth`): `ApiKey <base64 id:key>`, `Basic`, or `Bearer`. Nexura's Python adapters send `Bearer` for OpenSearch
  (spec 05, C8); real OpenSearch security usually expects Basic or a JWT/OIDC bearer, so `Basic` is the default recommendation here.
  Env: `ELASTICSEARCH_URL/API_KEY/USERNAME/PASSWORD`, `OPENSEARCH_URL/TOKEN/USERNAME/PASSWORD`.
* **OpenSearch engine** (`ElasticConfig::with_engine`): `Lucene` (default) or `Faiss`, both filter *inside* the `knn` clause. The legacy
  `nmslib` engine (post-filter only, deprecated) is not offered.
* **Scores**: Elasticsearch `_score` is `(1+cos)/2`, `1/(1+d^2)`, or for max_inner_product `ip+1` (ip>=0) / `1/(1-ip)`; inverted to
  cos, `1/(1+d)`, ip. OpenSearch Lucene: same; Faiss cosine is `1+cos` (formulas from recall, see below).
* **Dot** uses `max_inner_product` (ES >= 8.11) rather than `dot_product`, which requires unit-length vectors.
* **Filters** (`to_elastic_filter`): `term/terms/range/exists/wildcard` inside `bool filter/should/must_not`, paths `metadata.<path>`;
  `Ne/Nin/Not` use `must_not` (matches missing fields like the reference); `Contains` is `term` (array member) OR escaped `wildcard` substring.
* `k` is capped at 10 000 (`num_candidates` = `max(2k, 100)`, capped at 10 000).

## Verified vs not

Verified with `MockTransport` for both dialects: URLs, headers, NDJSON bulk bodies, mappings, kNN bodies, filters, score maths,
bulk `errors:true` in HTTP 200, error mapping. **Not verified against a live cluster.** Confirmed from the Elastic docs:
`dense_vector` mapping parameters and score formulas, top-level `knn` option shape. **Unconfirmed** (the OpenSearch documentation pages
were returned truncated/as redirects): `knn_vector` mapping details, which engines support `cosinesimil`, the OpenSearch score formulas
(Lucene vs Faiss cosine), and filter-inside-`knn` support per engine; these come from recall and are marked in the code.
Elasticsearch 9 may exclude vectors from `_source`; `fields` fallbacks cover search and get but have not been run against 9.x.

## Live conformance

`cargo test -p nexura-elastic -- --ignored live_conformance` runs `nexura_vectorstores::conformance::run_conformance` against
`ELASTICSEARCH_URL`, or against OpenSearch with `NEXURA_ELASTIC_LIVE_DIALECT=opensearch` and `OPENSEARCH_URL`; skipped when the URL
is unset and never run by default.
