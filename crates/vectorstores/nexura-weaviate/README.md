# nexura-weaviate

**Weaviate** REST + GraphQL connector implementing `nexura_core::VectorStore`. All I/O goes through
`nexura_core::http::HttpTransport`, so it is fully testable with `MockTransport`.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_weaviate::{WeaviateConfig, WeaviateStore};

# async fn demo() -> nexura_core::Result<()> {
let store = WeaviateStore::new(WeaviateConfig::new("http://localhost:8080").with_api_key("..."));
// or WeaviateStore::from_env()  (WEAVIATE_URL, WEAVIATE_API_KEY)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?; // class "Docs"
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Mapping

* **Class names** (`nexura_weaviate::class_name`): valid characters kept, first letter upper-cased, other bytes
  encoded `_xHH_`, `C` prepended if the name would not start with `A-Z` (`docs` -> `Docs`, `my docs` -> `My_x20_docs`).
* **Ids** become `uuid5(NAMESPACE_URL, id)` (`object_id`); the original id is the `nx_id` property.
* **Class**: `vectorizer: none`, `vectorIndexConfig.distance` = `cosine | dot | l2-squared`,
  `invertedIndexConfig.indexNullState: true`, dimension recorded in `description` (`nexura dims=N`, because Weaviate has
  no fixed dimension to read back). Properties `nx_id`, `nx_text`, `nx_meta` (full metadata as JSON text) plus typed,
  filterable metadata properties created on demand: `m_<hex(path)>_<s|n|b|sa|na>`.
* **Search**: GraphQL `Get { Class(nearVector:{vector:[..]}, limit, where) { .. _additional { id distance [vector] } } }`.
  `certainty` is not requested (only valid for cosine). **Count**: `Aggregate { Class(where) { meta { count } } }`.
  **get/delete**: `GET|DELETE /v1/objects/{Class}/{uuid}` (`?include=vector`). **upsert**: `POST /v1/batch/objects`.
* Auth: `Authorization: Bearer <key>`. GraphQL `errors` and batch `result.errors` inside HTTP 200 are turned into errors.
* **Scores** (docs: <https://docs.weaviate.io/weaviate/config-refs/distances>): cosine distance `1-cos` -> `1-d`;
  dot distance `-dot` -> `-d`; l2-squared -> `1/(1+sqrt(d))`.
* **Filters** (`to_weaviate_where`, rendered by `render_where` as bare-enum GraphQL): conditions on properties missing
  from the schema fold to constants; negations are pushed to leaves as "complement OR IsNull"; `Exists` is "any typed
  property at the path/below is not null"; `Contains` is `ContainsAny` on the array property or equality on the string one.

## Verified vs not

Verified with `MockTransport`: URLs, headers, bodies, GraphQL text, property creation, filter translation, id/class
mapping, score maths, error mapping. **Not verified against a live Weaviate.** Confirmed in docs: collection/property
naming, distances, filter operators and value fields, `IsNull`/`ContainsAny`/`ContainsNone`. From recall (the REST doc pages
gave no bodies): `POST /v1/schema`, property creation, batch request/response shape and replace-on-same-id semantics, object
GET/DELETE, `Not`-free negation was chosen because the `Not` operand shape is undocumented.

Known gaps: `Contains` on a string is equality (no negatable substring operator); filters do not see arrays of non-string/
non-number values, empty arrays or nulls; names differing only in first-letter case share a class; a metadata path holding
different types across records uses one property per type; `get`/`delete` issue one request per id.

## Live conformance

`cargo test -p nexura-weaviate -- --ignored live_conformance` runs `nexura_vectorstores::conformance::run_conformance`
against `WEAVIATE_URL` (+ `WEAVIATE_API_KEY`); skipped when unset and never run by default.
