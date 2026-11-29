# nexura-qdrant

Qdrant **REST** (not gRPC) connector implementing `nexura_core::VectorStore`. All I/O goes
through `nexura_core::http::HttpTransport`, so it is fully testable with `MockTransport`.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_qdrant::{QdrantConfig, QdrantStore};

# async fn demo() -> nexura_core::Result<()> {
let store = QdrantStore::new(QdrantConfig::new("http://localhost:6333").with_api_key("..."));
// or QdrantStore::from_env()  (QDRANT_URL, QDRANT_API_KEY)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Wire format (docs: <https://api.qdrant.tech/api-reference>)

| Operation | Request |
|---|---|
| ensure_collection | `GET /collections/{name}`; on 404 `PUT /collections/{name}` `{"vectors":{"size":N,"distance":"Cosine\|Dot\|Euclid"}}`; existing collections are verified (dimension -> `DimensionMismatch`, metric -> `Conflict`) |
| upsert | `PUT /collections/{name}/points?wait=true` `{"points":[{"id","vector","payload"}]}` (batched, default 256) |
| search | `POST /collections/{name}/points/query` `{"query":[..],"limit":k,"with_payload":true,"with_vector":bool,"filter":{..}}` (Query API; response `result.points[]`) |
| get | `POST /collections/{name}/points` `{"ids":[..],"with_payload":true,"with_vector":true}` |
| delete | `POST /collections/{name}/points/delete?wait=true` `{"points":[..]}` |
| count | `POST /collections/{name}/points/count` `{"exact":true,"filter":{..}}` |
| delete_collection / exists | `DELETE` / `GET /collections/{name}` (404 is idempotent / `false`) |

Auth: `api-key` header. The key never appears in `Debug` output or error messages.

* **Ids**: Qdrant ids must be uint or UUID, so every id becomes `uuid5(NAMESPACE_URL, id)`
  (`nexura_qdrant::point_id`); the original is stored as payload `nexura_id`.
  Payload: `{"nexura_id", "text", "metadata": {..}}`.
* **Cosine normalisation**: Qdrant L2-normalises vectors in Cosine collections on write, so `get` / `search` (with vectors) return the unit-length vector (`[0,0,5]` reads back as `[0,0,1]`). Direction and scores are preserved, magnitude is not. The live test sets `exact_vectors_in_cosine: false` for this reason.
* **Scores** are "higher is better": Cosine and Dot are used as returned; Euclid returns a
  distance, converted to `1 / (1 + d)`. `min_score` is applied after conversion.
* **Filters** (`to_qdrant_filter`): `And/Or/Not` -> `must/should/must_not`; `Eq` on strings/bools
  -> `match.value`, on numbers -> degenerate `range` (so `1 == 1.0`); `In`/`Nin` -> `match.any`
  (mixed types fall back to `should`); `Gt/Gte/Lt/Lte` -> `range`; `Exists` -> `must_not is_empty`;
  `Contains` -> `match.value` or (strings) `should[match.value, match.text]`; dotted paths ->
  `metadata.a.b` keys.

## Verified vs not

Verified with `MockTransport`: exact URLs, headers, bodies, filter JSON, id mapping, batching,
score conversion, error mapping, local dimension checks. **Not verified against a live Qdrant**
(no network in tests): the Euclid-is-distance behaviour and `is_empty` semantics rely on Qdrant's
documentation. Known differences: an empty `in` list or empty `or` is rejected with a validation
error; `Exists` also treats an empty array as absent; `Contains` on a string without a full-text
index relies on Qdrant's substring fallback for `match.text`. Only single unnamed vectors are
supported (collections with named vectors are rejected).
