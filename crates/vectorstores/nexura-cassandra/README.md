# nexura-cassandra

**Apache Cassandra 5 vector search** connector implementing `nexura_core::VectorStore`, using the `scylla` CQL driver (CQL native protocol over TCP; it supports Apache Cassandra).

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_cassandra::{CassandraConfig, CassandraStore};

# async fn demo() -> nexura_core::Result<()> {
let store = CassandraStore::new(
    CassandraConfig::new(["127.0.0.1:9042"]).with_credentials("cassandra", "cassandra").with_keyspace("nexura"),
);
// or CassandraStore::from_env(): CASSANDRA_CONTACT_POINTS, CASSANDRA_USERNAME, CASSANDRA_PASSWORD, CASSANDRA_KEYSPACE
store.ensure_collection(&CollectionConfig::new("docs", 3)).await?;
store.upsert("docs", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("docs", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Storage

One table per collection (`<prefix><name<=14 chars>_<sha256 prefix>`, always double-quoted, identifiers restricted to `[A-Za-z0-9_]`):

```
id text PRIMARY KEY, embedding vector<float, N>, text text, metadata_json text, meta map<text, text>
CREATE CUSTOM INDEX ... (embedding) USING 'StorageAttachedIndex' WITH OPTIONS = {'similarity_function': 'COSINE'|'DOT_PRODUCT'|'EUCLIDEAN'}
CREATE CUSTOM INDEX ... (ENTRIES(meta)) USING 'StorageAttachedIndex'
```

The table comment (`nexura:v1:dims=N:metric=...`) records dimensions and metric (no registry table). The keyspace is created with `SimpleStrategy` unless `create_keyspace` is off. Upsert is a CQL `INSERT` per record (full replace, so stale metadata disappears), run concurrently. All values (ids, text, metadata, vectors, filter keys/values) are bound parameters.

## Search and scores

`SELECT id, text, metadata_json, similarity_<fn>(embedding, ?) FROM t [WHERE ...] ORDER BY embedding ANN OF ? LIMIT k`. ANN statements run at `LOCAL_ONE` (the only level Cassandra 5 accepts). Server similarity values are inverted to Nexura scores: cosine and dot `2s - 1` (server uses `(1 + x) / 2`), euclidean `1 / (1 + sqrt(1/s - 1))` (server uses `1 / (1 + d^2)`); results are re-sorted by exact descending score. Limits: `top_k <= 1000` (server rule, `Validation` otherwise), dimensions 1..=8192, cosine rejects all-zero vectors.

## Filters

Flat scalar metadata is mirrored into `meta` with a type tag (`s:<string>`, `n:<number>`, `b:<bool>`; so `"2020"` and `2020` differ). SAI in Cassandra 5.0 supports only `AND` of equalities on map entries next to ANN, so the filters pushed to the server are:

* `Eq` on a top-level (undotted) key with a string, number or boolean value;
* `And` of those (flattened; empty `And` matches all).

All other filters (`Ne`, `In`, `Nin`, `Gt/Gte/Lt/Lte`, `Exists`, `Contains`, `Or`, `Not`, dotted nested paths, `Eq` null/array/object, values over 512 bytes) return `Validation` by default. Opt in with `CassandraConfig::with_client_side_scan_limit(n)`: such filters are then evaluated exactly with `Filter::matches` over a scan of the collection (`count` and `search`; search scores are exact `DistanceMetric::score`), failing with `Validation` if the collection has more than `n` rows. The choice is made from the filter shape only, never from a server error. Invalid filters (empty field names/segments, non-finite numbers) are always `Validation`.

## Verified vs not

Unit-tested without a server: DDL, all statements and bind parameters, identifier validation/hashing, comment round-trip, score conversion, metadata encoding, filter planning, config (env, masking), error classification, offline validation. Verified against a live `cassandra:5` container: `live_strict_filters` (pushdown results, type tags, `Validation` for the rest) and `live_conformance_client_side_filters` (`nexura_vectorstores::conformance::run_conformance_with`, all capability flags at their default `true`, client-side fallback enabled):

```
docker run -d --rm --name nexura-test-cassandra -p 127.0.0.1:59042:9042 -e MAX_HEAP_SIZE=512M -e HEAP_NEWSIZE=128M cassandra:5
NEXURA_TEST_CASSANDRA=127.0.0.1:59042 cargo test -p nexura-cassandra -- --ignored
```

Known gaps: no TLS and no DataStax Astra secure-connect bundle (see `nexura-astra`); `delete` returns `ids.len()` (Cassandra does not report existence); unfiltered `count` is a full `count(*)` scan; ANN is approximate and Cassandra marks SAI ANN as experimental (no paging, consistency ONE).
