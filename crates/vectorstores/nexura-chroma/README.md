# nexura-chroma

Chroma **HTTP API v2** connector implementing `nexura_core::VectorStore`. All I/O goes through
`nexura_core::http::HttpTransport` (tests use `MockTransport`).

```rust
use nexura_chroma::{ChromaConfig, ChromaStore};
use nexura_core::{CollectionConfig, VectorStore};

# async fn demo() -> nexura_core::Result<()> {
let store = ChromaStore::new(ChromaConfig::new("http://localhost:8000"));
// or ChromaStore::from_env()  (CHROMA_URL, CHROMA_API_KEY, CHROMA_TENANT, CHROMA_DATABASE)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
# Ok(()) }
```

## Wire format

Base: `/api/v2/tenants/{tenant}/databases/{db}/collections` (defaults `default_tenant` /
`default_database`). Source: Chroma OpenAPI (<https://api.trychroma.com/openapi.json>) and docs
(<https://docs.trychroma.com/reference/chroma-api/>, <https://docs.trychroma.com/docs/collections/configure>).

| Operation | Request |
|---|---|
| ensure_collection | `POST base` `{"name","get_or_create":true,"metadata":{"nexura_dimensions","nexura_metric"},"configuration":{"hnsw":{"space":"cosine\|ip\|l2"}}}`; existing collections are checked (dimension -> `DimensionMismatch`, metric -> `Conflict`) |
| exists / delete_collection | `GET` / `DELETE base/{name}` (404 -> `false` / idempotent) |
| upsert | `POST base/{id}/upsert` `{"ids","embeddings","documents","metadatas"}` (batched, default 100) |
| search | `POST base/{id}/query` `{"query_embeddings":[v],"n_results":k,"include":[..],"where","where_document"}` |
| get | `POST base/{id}/get` `{"ids","include":["documents","metadatas","embeddings"]}` |
| delete | `POST base/{id}/delete` `{"ids"}` |
| count | unfiltered `GET base/{id}/count`; filtered: paged `POST base/{id}/get` with `include: []` |

The collection id is resolved once per name (`GET base/{name}`) and cached.

Auth: `x-chroma-token: <key>` (default) or `Authorization: Bearer <key>` (`ChromaAuth::Bearer`).
Keys never appear in `Debug` output or errors.

## Score conversion (documented choice)

Chroma returns distances: `cosine` d = 1 - cos, `ip` d = 1 - dot, `l2` d = squared L2. Converted to
higher-is-better so scores equal `DistanceMetric::score`: cosine `1 - d`; ip `1 - d` (the dot
product); l2 `1 / (1 + sqrt(d))`. `min_score` applies after conversion. Collections without
nexura metadata fall back to `configuration_json.hnsw.space`, then `hnsw:space`, then l2
(Chroma's default).

## Filters

`to_chroma_filter` -> `where` (`$eq $ne $gt $gte $lt $lte $in $nin $and $or`). `Not` is pushed down
(De Morgan + operator inversion). `Contains` on the reserved pseudo-field `DOCUMENT_FIELD`
(`"__document__"`) becomes `where_document` `$contains` / `$not_contains` (top-level conjunct only).
Everything Chroma cannot express returns a `Validation` error: `Exists`, `Contains` on metadata,
dotted/nested paths, null/array/object operands, empty `in`/`or`, reserved `_nexura_*` keys.

## Metadata storage

Chroma metadata is flat scalars. Scalar top-level fields are stored natively (filterable); the full
metadata is also kept as JSON in `_nexura_meta`, so nested values, arrays and nulls round-trip
exactly. Missing text is stored as `""` and read back as `None`.

## Verified vs not

Verified with `MockTransport`: URLs, headers, bodies, filter translation, score conversion,
pagination, error mapping. **Live conformance passes** against Chroma (docker `chromadb/chroma`, loopback) with nested-path, Exists, metadata-Contains and null cases skipped via `ConformanceOptions`. Known gaps: Chroma
upsert may merge scalar metadata keys, so a replaced record can keep stale *filterable* scalar
keys (the full `_nexura_meta` is always replaced, so `get`/search results are exact);
`$ne`/`$nin`/negated ranges on records lacking the field follow Chroma semantics, which may
differ from `Filter::matches`; the request shapes for `query`/`get`/`delete`/`upsert` bodies come
from the OpenAPI examples and the Python adapter because the schemas were not fully published
in the spec.
