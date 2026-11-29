//! SQL the user runs to create collections.
//!
//! A collection is a table `public."{name}"(id text primary key, embedding vector(n), text,
//! metadata jsonb)` with an HNSW index and a SQL function `match_{name}(query_embedding)` that
//! returns every row ordered by distance together with a ready "higher is better" `score`.
//! PostgREST applies `limit` and horizontal filters to the function result; because the function is
//! a single-statement `language sql stable` function without `SET` clauses, Postgres inlines it, so
//! filters and the limit are planned together with the `ORDER BY` (an inner `LIMIT` would instead
//! make filters apply after the top-k and return too few rows).
//!
//! References: pgvector operators and index classes
//! <https://github.com/pgvector/pgvector#querying>, Supabase vector columns and the
//! `match_documents` pattern <https://supabase.com/docs/guides/ai/vector-columns>, PostgREST
//! function calls <https://docs.postgrest.org/en/stable/references/api/functions.html>.

use nexura_core::{DistanceMetric, NexuraError, Result};

/// Largest dimension pgvector can index with HNSW on the `vector` type.
pub const MAX_DIMENSIONS: usize = 2000;

/// Longest accepted collection name: leaves room for the `_embedding_hnsw` index suffix within
/// Postgres' 63-byte identifier limit.
const MAX_NAME: usize = 48;

/// Check that `name` can be a collection: `[a-z_][a-z0-9_]{0,47}`.
///
/// Lowercase-only names avoid Postgres case-folding surprises, and the restricted alphabet means a
/// name can never carry SQL or PostgREST syntax into a URL path, SQL statement or function name.
pub fn validate_collection_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    if !first_ok || name.len() > MAX_NAME || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return Err(NexuraError::validation(format!(
            "Supabase collection name '{name}' must match [a-z_][a-z0-9_]{{0,{}}}",
            MAX_NAME - 1
        )));
    }
    Ok(())
}

pub(crate) fn metric_word(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot",
        DistanceMetric::Euclidean => "euclidean",
    }
}

fn ops(m: DistanceMetric) -> (&'static str, &'static str, &'static str) {
    // (operator class, ORDER BY operator, score expression: higher is better)
    match m {
        DistanceMetric::Cosine => ("vector_cosine_ops", "<=>", "1 - (t.embedding <=> query_embedding)"),
        DistanceMetric::Dot => ("vector_ip_ops", "<#>", "(t.embedding <#> query_embedding) * -1"),
        DistanceMetric::Euclidean => ("vector_l2_ops", "<->", "1 / (1 + (t.embedding <-> query_embedding))"),
    }
}

/// The SQL that creates the table, index and `match_{collection}` function for a collection.
/// Run it once (SQL editor or migration) with a privileged role; it is idempotent.
///
/// Scores returned by the function are "higher is better" for every metric: cosine similarity
/// (`1 - cosine distance`), dot product (`-1 * negative inner product`) and `1 / (1 + l2)`.
pub fn setup_sql(collection: &str, dims: usize, metric: DistanceMetric) -> Result<String> {
    validate_collection_name(collection)?;
    if dims == 0 || dims > MAX_DIMENSIONS {
        return Err(NexuraError::validation(format!("Supabase dimensions must be between 1 and {MAX_DIMENSIONS}, got {dims}")));
    }
    let (class, order, score) = ops(metric);
    let word = metric_word(metric);
    Ok(format!(
        r#"create extension if not exists vector with schema extensions;

create table if not exists public."{collection}" (
  id text primary key,
  embedding extensions.vector({dims}) not null,
  text text,
  metadata jsonb not null default '{{}}'::jsonb
);
comment on table public."{collection}" is 'nexura:v1 dims={dims} metric={word}';
alter table public."{collection}" enable row level security;

create index if not exists "{collection}_embedding_hnsw"
  on public."{collection}" using hnsw (embedding extensions.{class});

create or replace function public."match_{collection}"(query_embedding extensions.vector({dims}))
returns table (id text, text text, metadata jsonb, embedding extensions.vector({dims}), score double precision)
language sql stable
as $$
  select t.id, t.text, t.metadata, t.embedding, {score}
  from public."{collection}" as t
  order by t.embedding {order} query_embedding
$$;

notify pgrst, 'reload schema';
"#
    ))
}

/// Optional admin functions that let [`SupabaseStore`](crate::SupabaseStore) create and drop
/// collections itself (`SupabaseConfig::with_admin_rpc(true)`).
///
/// `nexura_ensure_collection(p_name, p_dims, p_metric)` runs the same DDL as [`setup_sql`] and fails
/// with `nexura: dimension mismatch: existing=E requested=R` or `nexura: metric conflict: ...` when
/// the collection exists differently; `nexura_drop_collection(p_name)` removes it. Both are
/// `security definer`, validate the name against `[a-z_][a-z0-9_]{0,47}` and are executable only by
/// `service_role`: never grant them to `anon` or `authenticated`.
pub fn admin_sql() -> String {
    r#"create extension if not exists vector with schema extensions;

create or replace function public.nexura_ensure_collection(p_name text, p_dims integer, p_metric text default 'cosine')
returns void
language plpgsql
security definer
set search_path = public, extensions
as $fn$
declare
  v_class text;
  v_order text;
  v_score text;
  v_comment text;
  v_dims integer;
  v_metric text;
begin
  if p_name is null or p_name !~ '^[a-z_][a-z0-9_]{0,47}$' then
    raise exception 'nexura: invalid collection name';
  end if;
  if p_dims is null or p_dims < 1 or p_dims > 2000 then
    raise exception 'nexura: dimensions must be between 1 and 2000';
  end if;
  if p_metric = 'cosine' then
    v_class := 'vector_cosine_ops'; v_order := '<=>'; v_score := '1 - (t.embedding <=> query_embedding)';
  elsif p_metric = 'dot' then
    v_class := 'vector_ip_ops'; v_order := '<#>'; v_score := '(t.embedding <#> query_embedding) * -1';
  elsif p_metric = 'euclidean' then
    v_class := 'vector_l2_ops'; v_order := '<->'; v_score := '1 / (1 + (t.embedding <-> query_embedding))';
  else
    raise exception 'nexura: unknown metric %', p_metric;
  end if;

  if to_regclass(format('public.%I', p_name)) is not null then
    v_comment := obj_description(to_regclass(format('public.%I', p_name)), 'pg_class');
    if v_comment is null or v_comment !~ '^nexura:v1 dims=' then
      raise exception 'nexura: table % exists but was not created by nexura', p_name;
    end if;
    v_dims := substring(v_comment from 'dims=([0-9]+)')::integer;
    v_metric := substring(v_comment from 'metric=([a-z]+)');
    if v_dims <> p_dims then
      raise exception 'nexura: dimension mismatch: existing=% requested=%', v_dims, p_dims;
    end if;
    if v_metric <> p_metric then
      raise exception 'nexura: metric conflict: existing=% requested=%', v_metric, p_metric;
    end if;
    return;
  end if;

  execute format('create table public.%I (id text primary key, embedding extensions.vector(%s) not null, text text, metadata jsonb not null default %L::jsonb)', p_name, p_dims, '{}');
  execute format('comment on table public.%I is %L', p_name, format('nexura:v1 dims=%s metric=%s', p_dims, p_metric));
  execute format('alter table public.%I enable row level security', p_name);
  execute format('create index %I on public.%I using hnsw (embedding extensions.%s)', p_name || '_embedding_hnsw', p_name, v_class);
  execute format(
    'create or replace function public.%I(query_embedding extensions.vector(%s)) returns table (id text, text text, metadata jsonb, embedding extensions.vector(%s), score double precision) language sql stable as $b$ select t.id, t.text, t.metadata, t.embedding, %s from public.%I as t order by t.embedding %s query_embedding $b$',
    'match_' || p_name, p_dims, p_dims, v_score, p_name, v_order);
  perform pg_notify('pgrst', 'reload schema');
end;
$fn$;

create or replace function public.nexura_drop_collection(p_name text)
returns void
language plpgsql
security definer
set search_path = public, extensions
as $fn$
begin
  if p_name is null or p_name !~ '^[a-z_][a-z0-9_]{0,47}$' then
    raise exception 'nexura: invalid collection name';
  end if;
  execute format('drop function if exists public.%I(extensions.vector)', 'match_' || p_name);
  execute format('drop table if exists public.%I', p_name);
  perform pg_notify('pgrst', 'reload schema');
end;
$fn$;

revoke all on function public.nexura_ensure_collection(text, integer, text) from public, anon, authenticated;
revoke all on function public.nexura_drop_collection(text) from public, anon, authenticated;
grant execute on function public.nexura_ensure_collection(text, integer, text) to service_role;
grant execute on function public.nexura_drop_collection(text) to service_role;
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_restricted() {
        for ok in ["docs", "_x", "a1_b2", &"a".repeat(48)] {
            validate_collection_name(ok).unwrap();
        }
        for bad in ["", "Docs", "1a", "a-b", "a b", "a\"b", "a;drop", "docs/1", "ünï", &"a".repeat(49)] {
            assert!(matches!(validate_collection_name(bad), Err(NexuraError::Validation(_))), "{bad:?}");
        }
    }

    #[test]
    fn setup_sql_cosine() {
        let s = setup_sql("docs", 384, DistanceMetric::Cosine).unwrap();
        assert!(s.contains("create table if not exists public.\"docs\" ("));
        assert!(s.contains("embedding extensions.vector(384) not null"));
        assert!(s.contains("comment on table public.\"docs\" is 'nexura:v1 dims=384 metric=cosine';"));
        assert!(s.contains("using hnsw (embedding extensions.vector_cosine_ops)"));
        assert!(s.contains("create or replace function public.\"match_docs\"(query_embedding extensions.vector(384))"));
        assert!(s.contains("1 - (t.embedding <=> query_embedding)"));
        assert!(s.contains("order by t.embedding <=> query_embedding\n$$;"));
        assert!(!s.to_lowercase().contains("limit"), "an inner LIMIT would break filtered top-k");
        assert!(s.contains("language sql stable"));
        assert!(!s.contains("set search_path"), "SET clauses prevent function inlining");
    }

    #[test]
    fn setup_sql_other_metrics() {
        let d = setup_sql("d", 3, DistanceMetric::Dot).unwrap();
        assert!(d.contains("vector_ip_ops") && d.contains("(t.embedding <#> query_embedding) * -1") && d.contains("metric=dot"));
        let e = setup_sql("e", 3, DistanceMetric::Euclidean).unwrap();
        assert!(e.contains("vector_l2_ops") && e.contains("1 / (1 + (t.embedding <-> query_embedding))") && e.contains("metric=euclidean"));
    }

    #[test]
    fn setup_sql_rejects_bad_input() {
        for (n, d) in [("Bad", 3), ("a\"; drop table x; --", 3), ("ok", 0), ("ok", 2001)] {
            assert!(matches!(setup_sql(n, d, DistanceMetric::Cosine), Err(NexuraError::Validation(_))), "{n} {d}");
        }
        assert!(setup_sql("ok", 2000, DistanceMetric::Cosine).is_ok());
    }

    #[test]
    fn admin_sql_is_locked_down() {
        let a = admin_sql();
        assert!(a.contains("create or replace function public.nexura_ensure_collection("));
        assert!(a.contains("create or replace function public.nexura_drop_collection("));
        assert!(a.contains("security definer"));
        assert!(a.contains("'^[a-z_][a-z0-9_]{0,47}$'"));
        assert!(a.contains("revoke all on function public.nexura_ensure_collection(text, integer, text) from public, anon, authenticated;"));
        assert!(a.contains("grant execute on function public.nexura_drop_collection(text) to service_role;"));
        assert!(a.contains("nexura: dimension mismatch: existing=% requested=%"));
        // identifiers are only ever formatted with %I, never %s
        assert!(!a.contains("public.%s"));
    }
}
