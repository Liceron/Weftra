//! A reusable behavioural test-suite for any [`VectorStore`] implementation.
//!
//! Backend crates call [`run_conformance`] from their own (usually live, `#[ignore]`d) tests,
//! and this crate runs it against [`InMemoryVectorStore`](crate::memory::InMemoryVectorStore).
//! The function creates uniquely named collections and removes them afterwards, even on failure.

use std::collections::BTreeSet;
use std::sync::Arc;

use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorStore,
};
use serde_json::{json, Map, Value};
use uuid::Uuid;

macro_rules! check {
    ($cond:expr, $($arg:tt)+) => {
        if $cond {
        } else {
            return Err(NexuraError::Other(format!("conformance failure: {}", format!($($arg)+))));
        }
    };
}

fn meta(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn ids(results: &[nexura_core::VectorSearchResult]) -> Vec<String> {
    results.iter().map(|r| r.record.id.clone()).collect()
}

fn unique(tag: &str) -> String {
    let u = Uuid::new_v4().simple().to_string();
    format!("nxconf_{tag}_{}", &u[..12])
}

/// Which optional filter capabilities a store supports.
///
/// Every flag defaults to `true`, which runs the complete suite. A flag set to `false` skips
/// exactly the filter cases that need that capability; every other case still runs, and any
/// error a store returns from a case that is not skipped is reported as a failure.
///
/// Skipped case labels are printed to stderr by [`run_conformance_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConformanceOptions {
    /// Dotted paths such as `meta.score` address nested JSON objects (`eq nested`, `gt nested`).
    pub nested_metadata_filters: bool,
    /// `Filter::Exists` (`exists`, `exists null`, `not exists`).
    pub exists_filter: bool,
    /// `Filter::Contains` on metadata fields such as array membership (`contains array`,
    /// `nested boolean`). The reserved document field is not part of this suite.
    pub contains_on_metadata: bool,
    /// The store can filter on a metadata key whose stored value is `null` (`exists null`).
    pub null_metadata_values: bool,
    /// `get` returns a re-upserted vector exactly. Stores that L2-normalise vectors in Cosine
    /// collections (Qdrant) set this to `false`; the case then compares direction (normalised
    /// vectors) instead of exact components.
    pub exact_vectors_in_cosine: bool,
}

impl Default for ConformanceOptions {
    fn default() -> Self {
        Self { nested_metadata_filters: true, exists_filter: true, contains_on_metadata: true, null_metadata_values: true, exact_vectors_in_cosine: true }
    }
}

/// A capability a filter case depends on.
#[derive(Debug, Clone, Copy)]
enum Need {
    NestedMetadata,
    Exists,
    ContainsMetadata,
    NullMetadata,
}

impl Need {
    fn enabled(self, opts: &ConformanceOptions) -> bool {
        match self {
            Need::NestedMetadata => opts.nested_metadata_filters,
            Need::Exists => opts.exists_filter,
            Need::ContainsMetadata => opts.contains_on_metadata,
            Need::NullMetadata => opts.null_metadata_values,
        }
    }
}

/// Run the full `VectorStore` contract against `store`.
///
/// Covered: idempotent `ensure_collection`, dimension mismatch errors, empty results,
/// upsert/replace semantics, search ordering and scores for every [`DistanceMetric`], every
/// [`Filter`] operator (checked against [`Filter::matches`]), `get` ordering and missing ids,
/// `delete`, `count`, `top_k` bounds, `min_score` and `include_vectors`.
pub async fn run_conformance(store: Arc<dyn VectorStore>) -> Result<()> {
    run_conformance_with(store, ConformanceOptions::default()).await
}

/// Run the `VectorStore` contract, skipping only the filter cases whose capability `opts`
/// disables. See [`ConformanceOptions`]. Skipped cases are listed on stderr.
pub async fn run_conformance_with(store: Arc<dyn VectorStore>, opts: ConformanceOptions) -> Result<()> {
    for label in run_with_skips(store.as_ref(), &opts).await? {
        eprintln!("conformance: skipped filter case '{label}' (disabled by ConformanceOptions)");
    }
    Ok(())
}

/// Runs the suite and returns the labels of the filter cases skipped by `opts`.
async fn run_with_skips(store: &dyn VectorStore, opts: &ConformanceOptions) -> Result<Vec<&'static str>> {
    let created: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
    let out = run_inner(store, &created, opts).await;
    let names = created.lock().clone();
    for n in names {
        let _ = store.delete_collection(&n).await;
    }
    out
}

async fn make(store: &dyn VectorStore, created: &parking_lot::Mutex<Vec<String>>, tag: &str, dims: usize, metric: DistanceMetric) -> Result<String> {
    let name = unique(tag);
    created.lock().push(name.clone());
    store.ensure_collection(&CollectionConfig { name: name.clone(), dimensions: dims, metric }).await?;
    Ok(name)
}

async fn run_inner(
    store: &dyn VectorStore,
    created: &parking_lot::Mutex<Vec<String>>,
    opts: &ConformanceOptions,
) -> Result<Vec<&'static str>> {
    check!(!store.backend().is_empty(), "backend() must be non-empty");
    lifecycle_and_errors(store, created).await?;
    metric_ordering(store, created).await?;
    crud_and_bounds(store, created, opts).await?;
    filters(store, created, opts).await
}

async fn lifecycle_and_errors(store: &dyn VectorStore, created: &parking_lot::Mutex<Vec<String>>) -> Result<()> {
    let name = unique("life");
    created.lock().push(name.clone());
    check!(!store.collection_exists(&name).await?, "collection must not exist before ensure");
    let cfg = CollectionConfig { name: name.clone(), dimensions: 3, metric: DistanceMetric::Cosine };
    store.ensure_collection(&cfg).await?;
    store.ensure_collection(&cfg).await?; // idempotent
    check!(store.collection_exists(&name).await?, "collection must exist after ensure");

    // empty collection
    let q = VectorSearchQuery::new(vec![1.0, 0.0, 0.0], 5);
    check!(store.search(&name, &q).await?.is_empty(), "search on empty collection must be empty");
    check!(store.count(&name, None).await? == 0, "count on empty collection must be 0");
    check!(store.get(&name, &["nope".to_string()]).await?.is_empty(), "get of unknown id must be empty");
    check!(store.upsert(&name, vec![]).await? == 0, "empty upsert must write 0");

    // dimension mismatch
    let bad = CollectionConfig { name: name.clone(), dimensions: 4, metric: DistanceMetric::Cosine };
    check!(store.ensure_collection(&bad).await.is_err(), "ensure_collection with other dimensions must fail");
    check!(
        store.upsert(&name, vec![VectorRecord::new("x", vec![1.0, 2.0])]).await.is_err(),
        "upsert with wrong dimensions must fail"
    );
    check!(store.search(&name, &VectorSearchQuery::new(vec![1.0, 0.0], 3)).await.is_err(), "search with wrong dimensions must fail");
    check!(store.count(&name, None).await? == 0, "failed upsert must not write");

    store.delete_collection(&name).await?;
    check!(!store.collection_exists(&name).await?, "collection must be gone after delete_collection");
    Ok(())
}

async fn metric_ordering(store: &dyn VectorStore, created: &parking_lot::Mutex<Vec<String>>) -> Result<()> {
    let cases: [(DistanceMetric, Vec<Vec<f32>>, Vec<f32>); 3] = [
        (DistanceMetric::Cosine, vec![vec![1.0, 0.0], vec![0.8, 0.6], vec![0.0, 1.0], vec![-1.0, 0.2]], vec![1.0, 0.1]),
        (DistanceMetric::Dot, vec![vec![2.0, 0.0], vec![1.0, 0.5], vec![0.0, 1.0], vec![-1.0, 0.0]], vec![1.0, 0.0]),
        (DistanceMetric::Euclidean, vec![vec![0.0, 0.0], vec![1.0, 0.0], vec![3.0, 0.0], vec![10.0, 0.0]], vec![0.1, 0.0]),
    ];
    for (metric, vectors, query) in cases {
        let name = make(store, created, "metric", 2, metric).await?;
        let recs: Vec<VectorRecord> = vectors.iter().enumerate().map(|(i, v)| VectorRecord::new(format!("p{i}"), v.clone())).collect();
        store.upsert(&name, recs).await?;
        let mut expected: Vec<(String, f32)> =
            vectors.iter().enumerate().map(|(i, v)| (format!("p{i}"), metric.score(&query, v))).collect();
        expected.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let got = store.search(&name, &VectorSearchQuery::new(query.clone(), 10)).await?;
        check!(
            got.iter().map(|r| r.record.id.as_str()).collect::<Vec<_>>() == expected.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(),
            "{metric:?}: expected order {:?}, got {:?}",
            expected.iter().map(|e| &e.0).collect::<Vec<_>>(),
            ids(&got)
        );
        for (g, e) in got.iter().zip(&expected) {
            check!((g.score - e.1).abs() < 1e-3, "{metric:?}: score for {} expected {}, got {}", e.0, e.1, g.score);
        }
        check!(got.windows(2).all(|w| w[0].score >= w[1].score), "{metric:?}: scores must be descending");
    }
    Ok(())
}

async fn crud_and_bounds(store: &dyn VectorStore, created: &parking_lot::Mutex<Vec<String>>, opts: &ConformanceOptions) -> Result<()> {
    let name = make(store, created, "crud", 3, DistanceMetric::Cosine).await?;
    // ids deliberately include characters that backends must map (slashes, spaces, unicode)
    let all = ["doc/1", "ünï 2", "c3", "d four", "e5"];
    let recs: Vec<VectorRecord> = all
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let mut v = vec![0.1, 0.1, 0.1];
            v[i % 3] = 1.0 + i as f32;
            VectorRecord::new(*id, v).with_text(format!("text {i}")).with_metadata(meta(json!({"i": i})))
        })
        .collect();
    check!(store.upsert(&name, recs).await? == 5, "upsert must report records written");
    check!(store.count(&name, None).await? == 5, "count after upsert");

    // replace: same id, new content
    let mut m = Map::new();
    m.insert("only_new".into(), json!("yes"));
    store.upsert(&name, vec![VectorRecord::new("doc/1", vec![0.0, 0.0, 5.0]).with_text("replaced").with_metadata(m)]).await?;
    check!(store.count(&name, None).await? == 5, "replace must not add a record");
    let got = store.get(&name, &["doc/1".to_string()]).await?;
    check!(got.len() == 1, "get must find replaced record");
    check!(got[0].id == "doc/1", "get must return the original (unmapped) id, got {}", got[0].id);
    check!(got[0].text.as_deref() == Some("replaced"), "replaced text, got {:?}", got[0].text);
    check!(got[0].metadata.get("only_new") == Some(&json!("yes")), "replaced metadata missing new key");
    check!(!got[0].metadata.contains_key("i"), "replace must drop old metadata keys");
    if opts.exact_vectors_in_cosine {
        check!(got[0].vector.len() == 3 && (got[0].vector[2] - 5.0).abs() < 1e-4, "get must return the new vector");
    } else {
        let norm = |v: &[f32]| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter().map(|x| if n > 0.0 { x / n } else { *x }).collect()
        };
        let (g, e) = (norm(&got[0].vector), norm(&[0.0, 0.0, 5.0]));
        check!(g.len() == 3 && g.iter().zip(&e).all(|(a, b)| (a - b).abs() < 1e-4), "get must return the new vector's direction, got {:?}", got[0].vector);
    }

    // get: order follows request, unknown ids skipped
    let order = ["e5".to_string(), "missing".to_string(), "ünï 2".to_string()];
    let got = store.get(&name, &order).await?;
    check!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>() == vec!["e5", "ünï 2"], "get order: {:?}", got.iter().map(|r| &r.id).collect::<Vec<_>>());
    check!(store.get(&name, &[]).await?.is_empty(), "get with no ids is empty");

    // top_k bounds
    let q = VectorSearchQuery::new(vec![0.0, 0.0, 1.0], 0);
    check!(store.search(&name, &q).await?.is_empty(), "top_k = 0 must return nothing");
    let mut q = VectorSearchQuery::new(vec![0.0, 0.0, 1.0], 2);
    check!(store.search(&name, &q).await?.len() == 2, "top_k = 2 must return exactly 2");
    q.top_k = 1000;
    check!(store.search(&name, &q).await?.len() == 5, "top_k above count returns all");
    q.top_k = 1;
    let top = store.search(&name, &q).await?;
    check!(top[0].record.id == "doc/1", "nearest to [0,0,1] must be doc/1, got {}", top[0].record.id);
    check!(top[0].record.text.as_deref() == Some("replaced"), "search must return the stored text");

    // include_vectors / min_score
    q.top_k = 5;
    q.include_vectors = true;
    let with_v = store.search(&name, &q).await?;
    check!(with_v.iter().all(|r| r.record.vector.len() == 3), "include_vectors must return vectors");
    q.include_vectors = false;
    q.min_score = Some(0.99);
    let hi = store.search(&name, &q).await?;
    check!(!hi.is_empty() && hi.iter().all(|r| r.score >= 0.99), "min_score must drop low scores");
    q.min_score = Some(1.5);
    check!(store.search(&name, &q).await?.is_empty(), "min_score above any score gives nothing");

    // delete
    let removed = store.delete(&name, &["doc/1".to_string(), "never-existed".to_string()]).await?;
    check!(removed <= 2, "delete count sanity");
    check!(store.count(&name, None).await? == 4, "count after delete");
    check!(store.get(&name, &["doc/1".to_string()]).await?.is_empty(), "deleted record must be gone");
    check!(store.delete(&name, &[]).await? == 0, "delete of no ids is 0");
    check!(store.count(&name, None).await? == 4, "count unchanged by empty delete");
    Ok(())
}

async fn filters(
    store: &dyn VectorStore,
    created: &parking_lot::Mutex<Vec<String>>,
    opts: &ConformanceOptions,
) -> Result<Vec<&'static str>> {
    let name = make(store, created, "filt", 2, DistanceMetric::Cosine).await?;
    let data: Vec<(&str, Vec<f32>, Value)> = vec![
        ("r1", vec![1.0, 0.0], json!({"lang":"en","year":2020,"tags":["a","b"],"meta":{"score":5},"flag":true,"title":"hello world"})),
        ("r2", vec![0.9, 0.1], json!({"lang":"fr","year":2021,"tags":["b"],"meta":{"score":9}})),
        ("r3", vec![0.5, 0.5], json!({"lang":"en","year":2022,"tags":["c"],"note":null})),
        ("r4", vec![0.1, 0.9], json!({"lang":"de","year":2019.5,"meta":{"score":1},"title":"goodbye"})),
        ("r5", vec![0.0, 1.0], json!({})),
    ];
    let recs: Vec<VectorRecord> =
        data.iter().map(|(id, v, m)| VectorRecord::new(*id, v.clone()).with_text(*id).with_metadata(meta(m.clone()))).collect();
    store.upsert(&name, recs).await?;

    let s = |x: &str| json!(x);
    const NESTED: &[Need] = &[Need::NestedMetadata];
    const EXISTS: &[Need] = &[Need::Exists];
    const EXISTS_NULL: &[Need] = &[Need::Exists, Need::NullMetadata];
    const CONTAINS: &[Need] = &[Need::ContainsMetadata];
    const NONE: &[Need] = &[];
    let cases: Vec<(&str, &[Need], Filter)> = vec![
        ("eq string", NONE, Filter::eq("lang", "en")),
        ("eq int", NONE, Filter::eq("year", 2021)),
        ("eq bool", NONE, Filter::eq("flag", true)),
        ("eq nested", NESTED, Filter::eq("meta.score", 9)),
        ("eq no match", NONE, Filter::eq("lang", "zz")),
        ("ne", NONE, Filter::Ne { field: "lang".into(), value: s("en") }),
        ("in strings", NONE, Filter::In { field: "lang".into(), values: vec![s("fr"), s("de")] }),
        ("in ints", NONE, Filter::In { field: "year".into(), values: vec![json!(2020), json!(2022)] }),
        ("nin", NONE, Filter::Nin { field: "lang".into(), values: vec![s("en")] }),
        ("gt", NONE, Filter::Gt { field: "year".into(), value: 2020.0 }),
        ("gte", NONE, Filter::Gte { field: "year".into(), value: 2020.0 }),
        ("lt", NONE, Filter::Lt { field: "year".into(), value: 2020.0 }),
        ("lte", NONE, Filter::Lte { field: "year".into(), value: 2020.0 }),
        ("gt nested", NESTED, Filter::Gt { field: "meta.score".into(), value: 4.0 }),
        ("exists", EXISTS, Filter::Exists { field: "tags".into() }),
        ("exists null", EXISTS_NULL, Filter::Exists { field: "note".into() }),
        ("not exists", EXISTS, Filter::Not { filter: Box::new(Filter::Exists { field: "meta".into() }) }),
        ("contains array", CONTAINS, Filter::Contains { field: "tags".into(), value: s("b") }),
        ("and", NONE, Filter::and(vec![Filter::eq("lang", "en"), Filter::Gte { field: "year".into(), value: 2021.0 }])),
        ("or", NONE, Filter::or(vec![Filter::eq("lang", "fr"), Filter::eq("lang", "de")])),
        ("not", NONE, Filter::Not { filter: Box::new(Filter::eq("lang", "en")) }),
        (
            "nested boolean",
            CONTAINS,
            Filter::and(vec![
                Filter::or(vec![Filter::eq("lang", "en"), Filter::eq("lang", "fr")]),
                Filter::Not { filter: Box::new(Filter::Contains { field: "tags".into(), value: s("a") }) },
            ]),
        ),
    ];
    let mut skipped = Vec::new();
    for (label, needs, f) in cases {
        if !needs.iter().all(|n| n.enabled(opts)) {
            skipped.push(label);
            continue;
        }
        let ref_ids: BTreeSet<String> = data.iter().filter(|(_, _, m)| f.matches(m.as_object().unwrap())).map(|(id, _, _)| id.to_string()).collect();
        let n = store.count(&name, Some(&f)).await?;
        check!(n == ref_ids.len(), "filter '{label}': count {n}, expected {} ({ref_ids:?})", ref_ids.len());
        let got = store.search(&name, &VectorSearchQuery::new(vec![1.0, 0.2], 100).with_filter(f.clone())).await?;
        let got_ids: BTreeSet<String> = got.iter().map(|r| r.record.id.clone()).collect();
        check!(got_ids == ref_ids, "filter '{label}': search returned {got_ids:?}, expected {ref_ids:?}");
    }
    Ok(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::InMemoryVectorStore;
    use async_trait::async_trait;
    use nexura_core::VectorSearchResult;

    /// Wraps the in-memory store but ignores filters in `count`: conformance must notice.
    struct IgnoresCountFilter(InMemoryVectorStore);

    #[async_trait]
    impl VectorStore for IgnoresCountFilter {
        fn backend(&self) -> &'static str {
            "broken"
        }
        async fn ensure_collection(&self, c: &CollectionConfig) -> Result<()> {
            self.0.ensure_collection(c).await
        }
        async fn delete_collection(&self, n: &str) -> Result<()> {
            self.0.delete_collection(n).await
        }
        async fn collection_exists(&self, n: &str) -> Result<bool> {
            self.0.collection_exists(n).await
        }
        async fn upsert(&self, c: &str, r: Vec<VectorRecord>) -> Result<usize> {
            self.0.upsert(c, r).await
        }
        async fn search(&self, c: &str, q: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
            self.0.search(c, q).await
        }
        async fn get(&self, c: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
            self.0.get(c, ids).await
        }
        async fn delete(&self, c: &str, ids: &[String]) -> Result<usize> {
            self.0.delete(c, ids).await
        }
        async fn count(&self, c: &str, _f: Option<&Filter>) -> Result<usize> {
            self.0.count(c, None).await
        }
    }

    #[tokio::test]
    async fn detects_a_broken_store() {
        let err = run_conformance(Arc::new(IgnoresCountFilter(InMemoryVectorStore::new()))).await.unwrap_err();
        assert!(err.to_string().contains("conformance failure"), "{err}");
    }

    /// Visits `f` and every nested filter node, returning true if `pred` matches any of them.
    fn any_node(f: &Filter, pred: &dyn Fn(&Filter) -> bool) -> bool {
        pred(f)
            || match f {
                Filter::And { filters } | Filter::Or { filters } => filters.iter().any(|x| any_node(x, pred)),
                Filter::Not { filter } => any_node(filter, pred),
                _ => false,
            }
    }

    fn leaf_field(f: &Filter) -> Option<&str> {
        match f {
            Filter::Eq { field, .. }
            | Filter::Ne { field, .. }
            | Filter::In { field, .. }
            | Filter::Nin { field, .. }
            | Filter::Gt { field, .. }
            | Filter::Gte { field, .. }
            | Filter::Lt { field, .. }
            | Filter::Lte { field, .. }
            | Filter::Exists { field }
            | Filter::Contains { field, .. } => Some(field),
            Filter::And { .. } | Filter::Or { .. } | Filter::Not { .. } => None,
        }
    }

    fn has_dotted(f: &Filter) -> bool {
        any_node(f, &|n| leaf_field(n).is_some_and(|x| x.contains('.')))
    }

    fn has_exists(f: &Filter) -> bool {
        any_node(f, &|n| matches!(n, Filter::Exists { .. }))
    }

    /// Wraps the in-memory store and rejects (like Chroma does) any filter matching `pred`.
    struct Rejecting {
        inner: InMemoryVectorStore,
        pred: fn(&Filter) -> bool,
    }

    impl Rejecting {
        fn check(&self, f: Option<&Filter>) -> Result<()> {
            match f {
                Some(f) if (self.pred)(f) => Err(NexuraError::Validation("store cannot express this filter".into())),
                _ => Ok(()),
            }
        }
    }

    #[async_trait]
    impl VectorStore for Rejecting {
        fn backend(&self) -> &'static str {
            "rejecting"
        }
        async fn ensure_collection(&self, c: &CollectionConfig) -> Result<()> {
            self.inner.ensure_collection(c).await
        }
        async fn delete_collection(&self, n: &str) -> Result<()> {
            self.inner.delete_collection(n).await
        }
        async fn collection_exists(&self, n: &str) -> Result<bool> {
            self.inner.collection_exists(n).await
        }
        async fn upsert(&self, c: &str, r: Vec<VectorRecord>) -> Result<usize> {
            self.inner.upsert(c, r).await
        }
        async fn search(&self, c: &str, q: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
            self.check(q.filter.as_ref())?;
            self.inner.search(c, q).await
        }
        async fn get(&self, c: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
            self.inner.get(c, ids).await
        }
        async fn delete(&self, c: &str, ids: &[String]) -> Result<usize> {
            self.inner.delete(c, ids).await
        }
        async fn count(&self, c: &str, f: Option<&Filter>) -> Result<usize> {
            self.check(f)?;
            self.inner.count(c, f).await
        }
    }

    #[tokio::test]
    async fn default_options_run_every_case() {
        let store = InMemoryVectorStore::new();
        let skipped = run_with_skips(&store, &ConformanceOptions::default()).await.unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    #[tokio::test]
    async fn disabled_capabilities_skip_exactly_their_cases() {
        let store = InMemoryVectorStore::new();
        let off = ConformanceOptions { nested_metadata_filters: false, exists_filter: false, contains_on_metadata: false, null_metadata_values: false, exact_vectors_in_cosine: true };
        let skipped = run_with_skips(&store, &off).await.unwrap();
        assert_eq!(
            skipped,
            vec!["eq nested", "gt nested", "exists", "exists null", "not exists", "contains array", "nested boolean"]
        );
    }

    #[tokio::test]
    async fn nested_rejection_is_skipped_only_when_nested_capability_is_off() {
        let make = || Rejecting { inner: InMemoryVectorStore::new(), pred: has_dotted };

        // Default: the store's Validation error for nested paths is a failure, not swallowed.
        let err = run_with_skips(&make(), &ConformanceOptions::default()).await.unwrap_err();
        assert!(matches!(err, NexuraError::Validation(_)), "{err:?}");

        // With only the nested capability off, the nested cases are skipped and nothing else.
        let opts = ConformanceOptions { nested_metadata_filters: false, ..ConformanceOptions::default() };
        let skipped = run_with_skips(&make(), &opts).await.unwrap();
        assert_eq!(skipped, vec!["eq nested", "gt nested"]);
    }

    #[tokio::test]
    async fn unrelated_store_errors_are_not_swallowed() {
        // Nested capability is off, but this store also rejects Exists, which is still enabled.
        let store = Rejecting { inner: InMemoryVectorStore::new(), pred: has_exists };
        let opts = ConformanceOptions { nested_metadata_filters: false, ..ConformanceOptions::default() };
        let err = run_with_skips(&store, &opts).await.unwrap_err();
        assert!(matches!(err, NexuraError::Validation(_)), "{err:?}");
    }
}
