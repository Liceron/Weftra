# nexura-astra

DataStax **Astra DB Data API** connector implementing `nexura_core::VectorStore`. All I/O goes
through `nexura_core::http::HttpTransport`, so it is fully testable with `MockTransport`.

```rust
use nexura_astra::{AstraConfig, AstraStore};
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};

# async fn demo() -> nexura_core::Result<()> {
let store = AstraStore::new(
    AstraConfig::new("https://<db-id>-<region>.apps.astra.datastax.com").with_token("AstraCS:...").with_keyspace("default_keyspace"),
);
// or AstraStore::from_env()  (ASTRA_DB_API_ENDPOINT, ASTRA_DB_APPLICATION_TOKEN, ASTRA_DB_KEYSPACE)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Wire format (docs: <https://docs.datastax.com/en/astra-db-serverless/api-reference/overview.html>)

Every call is `POST {endpoint}/api/json/v1/{keyspace}[/{collection}]` with a `Token` header and a body
whose single key is the command.

| Operation | Command |
|---|---|
| ensure_collection | `findCollections {options:{explain:true}}`; if absent `createCollection {name, options:{vector:{dimension, metric}}}`; existing collections are verified (dimension -> `DimensionMismatch`, metric -> `Conflict`) |
| collection_exists / delete_collection | `findCollections` / `deleteCollection {name}` |
| upsert | one `findOneAndReplace {filter:{_id}, replacement:{_id,$vector,text,metadata}, options:{upsert:true}}` per record (bounded concurrency, `insertMany` would reject existing ids) |
| search | `find {sort:{$vector}, projection, options:{limit<=1000, includeSimilarity:true}, filter}` |
| get | `find {filter:{_id:{$in:[..]}}}` in chunks of 100, following `nextPageState` |
| delete | `deleteMany {filter:{_id:{$in:[..]}}}` in chunks of 100, repeated while `moreData` |
| count | `countDocuments {filter}` |

* Collection names must be 1-48 letters/digits/underscores (Astra rule); anything else is a validation error.
* Ids are stored unchanged as `_id`. Documents: `{"_id","$vector","text","metadata":{..}}`.
* **Errors**: the Data API reports most failures as HTTP 200 with a top-level `errors` array; those are
  mapped (`UNAUTHENTICATED_REQUEST` -> auth, `COLLECTION_NOT_EXIST` -> not found,
  `EXISTING_COLLECTION_DIFFERENT_SETTINGS` -> conflict). The token never appears in errors.
* **Scores**: `$similarity` is `(1+cos)/2` (cosine), `(1+dot)/2` (dot_product), `1/(1+d^2)` (euclidean); they
  are inverted to cosine / dot / `1/(1+d)` so higher is better and `min_score` is on that scale.
* **Filters** (`to_astra_filter`): `Eq/Gt/..` -> `$eq/$gt/..`; `In/Nin` -> `$in`/`$not($in)`; `Ne`/`Not` -> `$not`;
  `Exists` -> `$exists`; `Contains` -> `$in:[v]` (array membership or string *equality*); `And/Or` -> `$and/$or`;
  path `a.b` -> `metadata.a.b`, `&` escaped as `&&`.

## Verified vs not

Verified with `MockTransport` (exact URLs, headers, bodies, filters, pagination, `moreData` loops, 200-with-errors,
score maths against `DistanceMetric::score`). **Not verified against a live Astra DB.**
Confirmed from the official docs: endpoint shape, `Token` header, `createCollection`, `insertMany`, `find`
(sort/`$vector`/`includeSimilarity`/limits/`nextPageState`), filter operators. From recall (those doc pages
returned 404 or were truncated): `findCollections` explain response, `findOneAndReplace`, `deleteMany`
(`status.deletedCount`/`moreData`), `countDocuments` (`status.count`/`moreData`).

Known gaps / differences from `Filter::matches`:
* `null` metadata values are not persisted (Astra's `$exists` is true for nulls), so `get` returns metadata
  without null-valued keys; this is the only lossy round trip.
* `Contains` on a string field is equality, not substring (no such operator for collections).
* `count` fails with an error when the Data API reports `moreData` (exact counts above its limit are unavailable).
* `dot_product` collections are documented for unit-length vectors only.
* Upserts are one request per record (no bulk replace command).

## Live conformance

`cargo test -p nexura-astra -- --ignored live_conformance` runs
`nexura_vectorstores::conformance::run_conformance` against `ASTRA_DB_API_ENDPOINT`
(+ `ASTRA_DB_APPLICATION_TOKEN`, optional `ASTRA_DB_KEYSPACE`); it is skipped when the endpoint is unset and is
never run by default.
