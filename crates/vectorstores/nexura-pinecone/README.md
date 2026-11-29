# nexura-pinecone

**Pinecone** REST connector implementing `nexura_core::VectorStore`. All I/O goes through
`nexura_core::http::HttpTransport`, so it is fully testable with `MockTransport`.

```rust
use nexura_core::{CollectionConfig, VectorRecord, VectorSearchQuery, VectorStore};
use nexura_pinecone::{PineconeConfig, PineconeStore};

# async fn demo() -> nexura_core::Result<()> {
// the index (dimension 3, cosine) already exists; its data-plane host is known ...
let store = PineconeStore::new(PineconeConfig::new("my-index-abc.svc.us-east-1.pinecone.io").with_api_key("..."));
// ... or resolve the host from the index name: PineconeConfig::for_index("my-index")
// or PineconeStore::from_env()  (PINECONE_API_KEY, PINECONE_INDEX_HOST / PINECONE_INDEX_NAME)
store.ensure_collection(&CollectionConfig::new("tenant-a", 3)).await?; // creates namespace "tenant-a"
store.upsert("tenant-a", vec![VectorRecord::new("doc/1", vec![0.1, 0.2, 0.3]).with_text("hi")]).await?;
let hits = store.search("tenant-a", &VectorSearchQuery::new(vec![0.1, 0.2, 0.3], 5)).await?;
# Ok(()) }
```

## Collection <-> namespace mapping

One `PineconeStore` is bound to **one index**; a *collection* is a **namespace** in it. The index dimension and
metric are fixed when the index is provisioned (`PineconeStore::create_index/describe_index/delete_index`
wrap the control plane), so `ensure_collection` *checks* them: a different dimension is `DimensionMismatch`, a
different metric `Conflict`. It then creates the namespace explicitly (`POST /namespaces`, 409 is fine);
`collection_exists` / `delete_collection` are namespace lookup / delete (serverless indexes only).
A single index therefore cannot host collections with different dimensions or metrics.

## Wire format (docs: <https://docs.pinecone.io/reference/api/2025-10/>)

Headers: `Api-Key` (as documented; not `X-Api-Key`) and `X-Pinecone-Api-Version: 2025-10`.

| Operation | Request |
|---|---|
| dimension/metric check, unfiltered count | `POST {host}/describe_index_stats {}` |
| create / exists / delete namespace | `POST /namespaces {name}` / `GET /namespaces/{ns}` / `DELETE /namespaces/{ns}` |
| upsert | `POST /vectors/upsert {namespace, vectors:[{id,values,metadata}]}` (batched, default 100) |
| search | `POST /query {namespace, vector, topK<=10000, includeMetadata:true, includeValues, filter}` |
| get | `GET /vectors/fetch?namespace=..&ids=..&ids=..` (chunks of 100) |
| delete | `POST /vectors/delete {namespace, ids}` (chunks of 1000) |
| control plane | `POST https://api.pinecone.io/indexes`, `GET|DELETE /indexes/{name}` |

* **Ids**: every record id becomes `uuid5(NAMESPACE_URL, id)` (`nexura_pinecone::vector_id`); the original is stored as `nexura_id`.
* **Metadata** (Pinecone is flat, no nulls): each record stores `nexura_id`, `nexura_text`, `nexura_meta` (full metadata as
  JSON text, exact round trip) and one filterable key `m.<path>` per scalar / string-array leaf.
* **Scores**: cosine and dotproduct as returned; euclidean returns the *squared* L2 distance (inferred from the
  documented query example) and becomes `1/(1+sqrt(s))`.
* **Filters** (`to_pinecone_filter`): `$eq $ne $gt $gte $lt $lte $in $nin $exists $and $or`; `Not`/`Ne`/`Nin` are pushed to
  the leaves as "complement OR `$exists:false`" (avoids relying on how `$ne` treats missing fields); `Contains` -> `$eq`
  (array membership; string *equality*); arrays of non-strings, empty arrays and nulls are not filterable.
* **count**: unfiltered uses `describe_index_stats` (eventually consistent); filtered runs a bounded query of the
  namespace size (<= 10 000, otherwise an error) because serverless stats ignore filters.

## Verified vs not

Verified with `MockTransport`: URLs, headers, bodies, id mapping, metadata flattening/round trip, filters,
batching/chunking, scores, error mapping. **Not verified against a live Pinecone.** Confirmed in docs: upsert, query,
fetch, delete, describe_index_stats, create index, describe index, create namespace, filter operators. From recall
(doc pages not retrievable): `GET|DELETE /namespaces/{ns}` responses, `{$exists:false}` support, the euclidean
squared-distance definition. Pinecone is eventually consistent, so immediate read-after-write (as asserted by the
conformance suite) may need retries.

## Live conformance

`cargo test -p nexura-pinecone -- --ignored live_conformance` runs `nexura_vectorstores::conformance::run_conformance`
against `PINECONE_API_KEY` + `PINECONE_INDEX_HOST` (or `PINECONE_INDEX_NAME`); skipped when unset, never run by default.
**The full suite cannot go green against a single index**: it creates collections with dimensions 2 and 3 and all three
metrics, while one Pinecone index has one dimension and metric (it fails with `DimensionMismatch`/`Conflict` by design).
Use it to exercise one dimension/metric, or run the checks per index.
