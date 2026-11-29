# nexura-redis

**Redis Stack / Redis 8 (RediSearch)** vector connector implementing `nexura_core::VectorStore`, built on the `redis` crate (`tokio-comp`, `aio`).

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_redis::{RedisConfig, RedisStore, VectorAlgorithm};

# async fn demo() -> nexura_core::Result<()> {
let store = RedisStore::new(RedisConfig::new("redis://127.0.0.1:6379").with_algorithm(VectorAlgorithm::hnsw()));
// or RedisStore::from_env()  (REDIS_URL)
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

Requires the search module (Redis Stack, or Redis 8+). Docs used: <https://redis.io/docs/latest/develop/ai/search-and-query/vectors/> (the URL given in the task returned 404; the page is now under `/develop/ai/search-and-query/vectors/`).

## Wire format

| Operation | Commands |
|---|---|
| ensure | `HGETALL nxmeta:<tag>`; else `FT.CREATE nxidx:<tag> ON HASH PREFIX 1 nxdoc:<tag>: SCHEMA vector VECTOR FLAT 6 TYPE FLOAT32 DIM <d> DISTANCE_METRIC COSINE\|IP\|L2` (or `HNSW 12 M .. EF_CONSTRUCTION .. EF_RUNTIME ..`), then `HSETNX nxmeta:<tag> name/dims/metric` |
| upsert | per record, in `MULTI/EXEC`: `DEL key` + `HSET key id [text] metadata <json> vector <LE FLOAT32 bytes> <derived metadata fields>`; new metadata attributes first `FT.ALTER idx SCHEMA ADD <field> TAG SEPARATOR \x1f CASESENSITIVE` / `NUMERIC` |
| search | `FT.SEARCH idx "(<prefilter>)=>[KNN k @vector $BLOB AS __nx_dist]" PARAMS 2 BLOB <bytes> SORTBY __nx_dist ASC RETURN 4 id text metadata __nx_dist LIMIT 0 k DIALECT 2` (HNSW: `[KNN k @vector $BLOB]=>{$EF_RUNTIME: $EF; $YIELD_DISTANCE_AS: __nx_dist}`) |
| get / delete | pipelined `HMGET key id text metadata vector` / `DEL key..` |
| count | `FT.SEARCH idx <expr> LIMIT 0 0 DIALECT 2` |
| drop | `FT.DROPINDEX idx DD` + `DEL nxmeta:<tag>` |

* Collection names map to `<sanitized>_<sha256 prefix>` tags; ids are used unchanged in keys and stored in the `id` field.
* **Scores** (higher is better): `COSINE` distance `d` -> `1 - d`; `IP` distance `1 - u.v` -> `1 - d` (the dot product); `L2` -> `1 / (1 + sqrt(d))` because the server reports the *squared* distance (the doc page prints a square-root formula, so this is configurable: `RedisConfig::with_l2_is_squared(false)`).
* **Filters** use typed derived attributes per metadata path (string TAG, bool TAG, number NUMERIC, array-element TAG with type prefixes, exists TAG), so types never collide. Nested objects are flattened to dotted paths (nested filters work). Every `Filter` operator is supported; unknown attributes fold to constants because RediSearch rejects unknown fields; values are TAG-escaped (no query injection).
* FLAT (exact) is the default algorithm; HNSW is opt-in.

## Verified vs not

Verified by unit tests: all command argument vectors, filter expressions, escaping, derived fields, score conversion, reply parsing, config/masking, offline validation. **Not verified against a live server**: run `NEXURA_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test -p nexura-redis -- --ignored`. Unconfirmed against docs: negated unions such as `(-(a) | b)`, `FT.ALTER` behaviour on very old versions, whether `L2` is squared on your server.

## Known gaps

* Limits (all `Validation` errors): `null`/array/object filter operands, empty-string `Eq`/`In` values (empty TAGs are not indexable), metadata strings containing U+001F (the TAG separator), more than 10 000 results (`top_k`), empty path segments in keys.
* `Contains` on arrays is element membership; substring matching on string fields is not supported (it is exact equality).
* Array elements that are objects/arrays are not indexed (still stored in the `metadata` JSON).
* Redis limits the number of schema fields per index; many distinct metadata keys can hit it (server error).
