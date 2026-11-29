# nexura-supabase

Supabase connector implementing `nexura_core::VectorStore` over **PostgREST + pgvector**. All I/O goes
through `nexura_core::http::HttpTransport`, so it is testable with `MockTransport`.

PostgREST cannot run DDL or pgvector operators, so a collection is a table plus a `match_{table}` SQL
function that you install with SQL this crate generates:

```rust
use nexura_core::DistanceMetric;
use nexura_supabase::{setup_sql, SupabaseConfig, SupabaseStore};

# async fn demo() -> nexura_core::Result<()> {
// 1. run this once in the Supabase SQL editor / a migration (idempotent)
println!("{}", setup_sql("docs", 384, DistanceMetric::Cosine)?);
// 2. use the store
let store = SupabaseStore::new(SupabaseConfig::new("https://abcd.supabase.co", "sb_secret_..."));
// or SupabaseStore::from_env()  (SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY | SUPABASE_KEY)
use nexura_core::{CollectionConfig, VectorStore};
store.ensure_collection(&CollectionConfig::new("docs", 384)).await?; // verifies table + dimensions
# Ok(()) }
```

## What `setup_sql(collection, dims, metric)` creates

`public."{collection}"(id text primary key, embedding extensions.vector(dims), text text, metadata jsonb)`,
an HNSW index (`vector_cosine_ops` / `vector_ip_ops` / `vector_l2_ops`), RLS enabled, a table comment
`nexura:v1 dims=N metric=M`, and

```sql
create or replace function public."match_docs"(query_embedding extensions.vector(384))
returns table (id text, text text, metadata jsonb, embedding extensions.vector(384), score double precision)
language sql stable as $$
  select t.id, t.text, t.metadata, t.embedding, 1 - (t.embedding <=> query_embedding)
  from public."docs" as t order by t.embedding <=> query_embedding $$;
```

The function has **no inner `LIMIT`** and no `SET` clause: PostgREST applies `limit` and the filter to the
function result, and Postgres inlines such a function so both are planned with the `ORDER BY`. (An inner
`LIMIT` would apply filters after the top-k and return too few rows.) The returned `score` is already
"higher is better" for every metric: `1 - cosine distance`, `-1 * (<#> negative inner product)`,
`1 / (1 + l2)`. Collection names must match `[a-z_][a-z0-9_]{0,47}`; dimensions 1..=2000 (HNSW limit).
Requires pgvector's HNSW (>= 0.5); filtered ANN recall depends on `hnsw.ef_search` / iterative scan.

## Wire format (docs: <https://docs.postgrest.org>, <https://supabase.com/docs/guides/ai/vector-columns>)

All under `{url}/rest/v1`:

| Operation | Request |
|---|---|
| upsert | `POST /{table}?on_conflict=id`, `Prefer: resolution=merge-duplicates,return=minimal`, rows `{id, embedding, text, metadata}` (batched, default 200) |
| search | `POST /rpc/match_{table}?select=id,text,metadata,score[,embedding]&limit=k&and=(..)` body `{"query_embedding":[..]}` |
| get | `GET /{table}?select=id,text,metadata,embedding&id=in.("a","b")` |
| delete | `DELETE /{table}?select=id&id=in.(..)`, `Prefer: return=representation` (the returned rows are counted) |
| count | `HEAD /{table}?select=id&and=(..)`, `Prefer: count=exact`, total from `Content-Range` |
| exists | `HEAD /{table}?select=id` (404 = missing) |
| ensure_collection | verify-only (default): exists check, then a zero-vector probe of `match_{table}` which makes pgvector reject a wrong dimension. With `admin_rpc`: `POST /rpc/nexura_ensure_collection` |
| delete_collection | only with `admin_rpc`: `POST /rpc/nexura_drop_collection`; otherwise a `Capability` error |

Headers: `apikey`; `Authorization: Bearer` is sent when the key is a JWT (legacy `anon`/`service_role` keys,
`eyJ...`) or when `with_bearer_token` is set. The new `sb_publishable_` / `sb_secret_` keys are not JWTs and,
per the Supabase docs, go only in `apikey`. `Accept-Profile` / `Content-Profile` for `with_schema`. Keys never
appear in `Debug` output or error messages.

**ensure_collection and DDL.** Verify-only mode cannot create tables (PostgREST cannot): it returns `NotFound`
pointing at `setup_sql`. It cannot check the metric (nothing readable through PostgREST); a wrong dimension
is detected. Opt-in admin mode: run `nexura_supabase::admin_sql()` once; it installs
`security definer` functions `nexura_ensure_collection(p_name, p_dims, p_metric)` and
`nexura_drop_collection(p_name)` (name-validated, `%I`-formatted, executable by `service_role` only) so
`SupabaseConfig::with_admin_rpc(true)` can create/verify (dimension -> `DimensionMismatch`, metric ->
`Conflict`) and drop collections. Use only with the service key, never in a client app.

## Filters (`to_postgrest_filter`)

One logic-tree parameter `and=(..)` / `or=(..)` over `metadata->k` (jsonb, numbers/booleans) and
`metadata->>k` (text, strings); nested `a.b` -> `metadata->a->>b`. Per the PostgREST docs `->>` compares as
text and `->` is needed for numbers (the task text suggested `->>` everywhere; the docs win). Negation
(`Ne`, `Nin`, `Not`) is pushed to the leaves so records **missing the field match**, like `Filter::matches`.
`Exists` = `not.is.null` and `neq.null` (JSON null is not SQL NULL). Numeric ranges add fences from the jsonb
type ordering (`Object > Array > Boolean > Number > String > Null`: `x < false` / `x > -1.797e308`) because
PostgREST cannot call `jsonb_typeof`. `Contains` = `cs.["v"]` (array membership) or, for strings, a `like`
substring restricted to jsonb strings.

Validation errors: empty/odd field names (segments must be `[A-Za-z0-9_-]` and not all digits), null/array/object
operands for equality and `in`, non-finite numbers, `*` or `\` inside a `Contains` substring. Values are
double-quoted and escaped in logic trees and `in.(..)` lists, and the whole parameter is percent-encoded.
Known limits: string equality compares the `->>` text (number `3` also matches `"3"`); numbers beyond
+-1.797e308 are not comparable.

## Verified vs not

Verified with `MockTransport`: exact URLs, query parameters, headers, JSON bodies, filter translation
(including negation, escaping, unsupported cases), SQL text generation, score handling, error mapping,
secret redaction. **Not verified against a live Supabase / PostgREST / Postgres**: no server was available.
Everything below is from the documentation only: the SQL in `setup_sql` / `admin_sql` has never been executed;
PostgREST's parsing of quoted values inside `and=(..)` trees, `not.` on leaf operators, `cs`/`like` on jsonb
paths, `eq.null`, and the jsonb ordering fences; inlining of the `match_*` function; the `Content-Range` of
HEAD counts.
`cargo test -p nexura-supabase -- --ignored` runs the conformance suite against a real project
(`NEXURA_TEST_SUPABASE_URL`, `NEXURA_TEST_SUPABASE_KEY`; needs `admin_sql()` installed) and is expected to be the
first real check of the filter syntax.
