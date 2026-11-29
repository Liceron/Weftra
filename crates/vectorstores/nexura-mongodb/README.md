# nexura-mongodb

**MongoDB Atlas Vector Search** connector implementing `nexura_core::VectorStore`, built on the official `mongodb` 3.x driver.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_mongodb::{MongoDbConfig, MongoDbStore};

# async fn demo() -> nexura_core::Result<()> {
let store = MongoDbStore::new(
    MongoDbConfig::new("mongodb+srv://user:pass@cluster.example.mongodb.net")
        .with_database("app")
        .with_filter_fields(["lang", "year"]), // metadata fields usable in search filters
);
// or MongoDbStore::from_env()  (MONGODB_URI, MONGODB_DATABASE)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?; // waits until the search index is queryable
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

Requires MongoDB Atlas (or an Atlas local deployment); plain `mongod` rejects `createSearchIndexes` / `$vectorSearch` (reported as a `Capability` error).
Docs: <https://www.mongodb.com/docs/atlas/atlas-vector-search/vector-search-stage/> (stage fields, filter operators, score range, `numCandidates` <= 10000 and >= `limit`).

## Layout and operations

* One MongoDB collection per Nexura collection (`nx_<sanitized>_<hash>`), documents `{_id, embedding, text?, metadata}`; a registry collection stores dimensions and similarity for dimension checks.
* `ensure_collection`: `create` collection, then `createSearchIndexes` with `{"name": "nexura_vector_index", "type": "vectorSearch", "definition": {"fields": [{"type": "vector", "path": "embedding", "numDimensions": d, "similarity": "cosine|dotProduct|euclidean"}, {"type": "filter", "path": "metadata.<field>"}...]}}`, polling `$listSearchIndexes` until `queryable`.
* `upsert`: `replace_one({_id}, doc).upsert(true)` (concurrent, last duplicate wins). `get`: `find({_id: {$in}})` reordered to request order. `delete`: `delete_many({_id: {$in}})`. `count`: `count_documents(filter)`.
* `search`: `[{$vectorSearch: {index, path: "embedding", queryVector, numCandidates | exact: true, limit, filter?}}, {$project: {_id, text, metadata, score: {$meta: "vectorSearchScore"}}}]`. ANN `numCandidates = top_k * 20` (<= 10000); `with_exact(true)` uses ENN.
* **Scores** (`vectorSearchScore` is `0..=1`): cosine and dotProduct use `(1 + x) / 2`, so the connector returns `2s - 1` (equal to cosine similarity / dot product); euclidean `1 / (1 + d^2)` is inverted and returned as `1 / (1 + d)` (configurable with `with_euclidean_score_squared(false)`).

## Filters

`Filter` becomes MQL over `metadata.<path>`. Two modes (`to_mql_filter`):

* **Search pre-filter** (`$vectorSearch.filter`): only `$eq $ne $gt $gte $lt $lte $in $nin $exists $nor $and $or` on string/number/bool operands, and **only on fields declared with `MongoDbConfig::with_filter_fields` before the collection was created** (Atlas requires indexed filter fields; adding fields later means updating the Atlas index yourself). Anything else is a `Validation` error with an explanatory message. `Not` is `$nor`. `Exists` is `$exists: true` (an explicit `null` also matches) and `Contains` is `$eq` (array membership or scalar equality; no substring matching).
* **Count** (`count_documents`): full MQL with exact reference semantics (`Exists` = `$ne: null`, `Contains` via `$expr`, `null` equality via `$type`).

## Verified vs not

Unit-tested without a server: pipelines, index definitions and commands, every filter operator in both modes, score conversion, registry/record documents, result parsing, BSON round-trip, error classification, offline validation. **Not verified against a live Atlas cluster**: run `NEXURA_TEST_MONGODB_URI=... cargo test -p nexura-mongodb -- --ignored` (`live_conformance` declares the suite's filter fields, uses ENN and a 3 s settle delay). Expected live differences: the conformance suite filters on `note` (null) and `meta` (an object) which Atlas cannot filter exactly; euclidean scoring formula and the 0..1 score formulas come from MongoDB's similarity docs as recalled (the page section stating them was not retrievable), and `dotProduct` needs normalised vectors, which the conformance suite's dot-product case does not use.

Known gaps: search indexes are eventually consistent (use `with_settle_delay` if you need read-after-write); `top_k` above 10 000 is a validation error; filter fields cannot be changed after creation through this crate.
