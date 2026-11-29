# nexura-milvus

**Milvus / Zilliz Cloud RESTful v2** connector implementing `nexura_core::VectorStore`. All I/O goes through
`nexura_core::http::HttpTransport`, so it is fully testable with `MockTransport`.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_milvus::{MilvusConfig, MilvusStore};

# async fn demo() -> nexura_core::Result<()> {
let store = MilvusStore::new(MilvusConfig::new("http://localhost:19530").with_token("root:Milvus").with_db_name("default"));
// or MilvusStore::from_env()  (MILVUS_URL, MILVUS_TOKEN, MILVUS_DB_NAME)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Wire format (docs: <https://milvus.io/api-reference/restful/v2.5.x/v2/>)

All calls are `POST {url}/v2/vectordb/<op>` with `Authorization: Bearer <token>` and `dbName` + `collectionName`.

| Operation | Request |
|---|---|
| exists / ensure | `collections/has` -> `data.has`; existing collections are described (`collections/describe`) and verified |
| create | `collections/create` with a custom schema: `id` VarChar PK (<=512), `vector` FloatVector, `text` VarChar, `metadata` JSON; `indexParams` AUTOINDEX with the metric; `params.consistencyLevel: Strong` |
| drop | `collections/drop` (skipped when the collection is absent) |
| upsert | `entities/upsert {data:[{id,vector,text,metadata}]}` (batched, default 100) |
| search | `entities/search {data:[v], annsField:"vector", limit<=16383, filter, outputFields, consistencyLevel}` |
| get | `entities/get {id:[..], outputFields}` |
| delete | `entities/delete {filter:"id in [..]"}` |
| count | `entities/query {filter, outputFields:["count(*)"], consistencyLevel:"Strong"}` |

* Responses are `{code, data}`; a non-zero `code` (also inside HTTP 200) is mapped to a typed error. The token never appears in errors.
* Dimensions must be 2..=32768. Ids longer than 512 characters are rejected.
* **Scores**: `COSINE`/`IP` are used as returned (higher is better). `L2` returns the distance before the square
  root (squared distance, from the Milvus metric docs, recalled), converted with `1/(1+sqrt(d))`.
* **Filters** (`to_milvus_filter`) over the JSON field: `metadata["a"]["b"] == "x"`, `!=`, `in [..]`, `>`..`<=`,
  `is not null` (exists), `json_contains(..)` (+ `like "%v%"` for strings), `and`/`or`; strings are JSON-quoted
  (no injection). Negations are pushed to the leaves with `is null or ...` so missing keys match like `Filter::matches`.

## Verified vs not

Verified with `MockTransport`: URLs, headers, bodies, filter expressions, id quoting, batching, score
conversion, error mapping. **Not verified against a live Milvus/Zilliz.** Confirmed in docs: create, search,
query, get, has, describe, filter operators, `json_contains`, JSON key access. **Unconfirmed** (docs pages did
not cover them): `is null` / `is not null` on JSON keys (used for `Exists` and negations; needs a recent Milvus),
`like` on JSON keys, the `upsert`/`delete`/`drop` page details (shapes taken from the Python adapter), and
`count(*)` through `entities/query` with an empty filter (taken from the Python adapter).

Known gaps: empty `in`/`nin`/`and`/`or` lists and `contains` substrings containing `%`, `_` or `\` are validation
errors; `delete` reports the number of ids requested (Milvus does not return a count).

## Live conformance

`cargo test -p nexura-milvus -- --ignored live_conformance` runs
`nexura_vectorstores::conformance::run_conformance` against `MILVUS_URL` (+ `MILVUS_TOKEN`, `MILVUS_DB_NAME`);
skipped when `MILVUS_URL` is unset and never run by default.
