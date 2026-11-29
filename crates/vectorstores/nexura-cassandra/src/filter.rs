//! Planning of the portable [`Filter`] against Cassandra 5 SAI.
//!
//! ## What SAI can do
//!
//! Metadata is stored twice: the full object as JSON text (`metadata_json`) and a flat
//! `map<text, text>` column (`meta`) holding the top-level *scalar* entries with a type tag
//! (`s:<string>`, `n:<number>`, `b:<bool>`), indexed with `ENTRIES(meta)`. Cassandra 5.0 SAI can
//! combine `meta[key] = value` conditions with `AND` next to an `ANN OF` ordering, but has no
//! `OR`, `IN`, `!=`/`NOT`, and no range comparison on map values. So the filters pushed to the
//! server are exactly:
//!
//! * `Eq` on a top-level (undotted) field with a string, number or boolean value, and
//! * `And` of such (nested `And` is flattened; an empty `And` matches everything).
//!
//! Everything else (`Ne`, `In`, `Nin`, `Gt/Gte/Lt/Lte`, `Exists`, `Contains`, `Or`, `Not`, dotted
//! nested paths, `Eq` with `null`/array/object values, over-long keys or values) is
//! [`FilterPlan::Unsupported`]: by default the store answers it with a `Validation` error; with
//! [`CassandraConfig::with_client_side_scan_limit`](crate::CassandraConfig::with_client_side_scan_limit)
//! it is evaluated exactly (via `Filter::matches`) over a bounded scan instead.
//!
//! The plan is decided statically from the filter shape, never from a server error.
//! Invalid filters (empty field names or path segments, non-finite numbers) are always
//! `Validation` errors.

use nexura_core::{Filter, NexuraError, Result};

use crate::cql::{encode_scalar, MAX_INDEXED_BYTES};

/// How a filter will be executed.
#[derive(Debug, Clone, PartialEq)]
pub enum FilterPlan {
    /// SAI-expressible: `(key, encoded value)` equality conditions joined by `AND`.
    Pushdown(Vec<(String, String)>),
    /// Not expressible in SAI; the string says why.
    Unsupported(String),
}

/// Validate `filter` and decide how to run it.
pub fn plan_filter(filter: &Filter) -> Result<FilterPlan> {
    validate(filter)?;
    let mut conds = Vec::new();
    Ok(match collect(filter, &mut conds) {
        Ok(()) => FilterPlan::Pushdown(conds),
        Err(reason) => FilterPlan::Unsupported(reason),
    })
}

fn check_field(field: &str) -> Result<()> {
    if field.is_empty() || field.split('.').any(str::is_empty) {
        return Err(NexuraError::validation(format!("cassandra filter: invalid field name '{field}'")));
    }
    Ok(())
}

fn check_number(n: f64) -> Result<()> {
    if !n.is_finite() {
        return Err(NexuraError::validation("cassandra filter: non-finite number"));
    }
    Ok(())
}

fn validate(f: &Filter) -> Result<()> {
    match f {
        Filter::Eq { field, .. } | Filter::Ne { field, .. } | Filter::In { field, .. } | Filter::Nin { field, .. } | Filter::Exists { field } | Filter::Contains { field, .. } => {
            check_field(field)
        }
        Filter::Gt { field, value } | Filter::Gte { field, value } | Filter::Lt { field, value } | Filter::Lte { field, value } => {
            check_field(field)?;
            check_number(*value)
        }
        Filter::And { filters } | Filter::Or { filters } => filters.iter().try_for_each(validate),
        Filter::Not { filter } => validate(filter),
    }
}

fn collect(f: &Filter, out: &mut Vec<(String, String)>) -> std::result::Result<(), String> {
    match f {
        Filter::Eq { field, value } => {
            if field.contains('.') {
                return Err(format!("nested field '{field}' is not indexed by SAI (only top-level scalar metadata keys are)"));
            }
            if field.len() > MAX_INDEXED_BYTES {
                return Err(format!("field name longer than {MAX_INDEXED_BYTES} bytes is not indexed"));
            }
            match encode_scalar(value) {
                Some(enc) => {
                    out.push((field.clone(), enc));
                    Ok(())
                }
                None => Err(format!("eq on '{field}' needs a string, number or boolean value of at most {MAX_INDEXED_BYTES} bytes")),
            }
        }
        Filter::And { filters } => filters.iter().try_for_each(|c| collect(c, out)),
        Filter::Ne { .. } => Err("ne is not supported by SAI".into()),
        Filter::In { .. } => Err("in is not supported by SAI map-entry indexes".into()),
        Filter::Nin { .. } => Err("nin is not supported by SAI".into()),
        Filter::Gt { .. } | Filter::Gte { .. } | Filter::Lt { .. } | Filter::Lte { .. } => {
            Err("numeric range filters are not supported on the text map index".into())
        }
        Filter::Exists { .. } => Err("exists is not supported by SAI".into()),
        Filter::Contains { .. } => Err("contains is not supported by SAI".into()),
        Filter::Or { .. } => Err("or is not supported by SAI in Cassandra 5.0".into()),
        Filter::Not { .. } => Err("not is not supported by SAI".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pd(f: &Filter) -> Vec<(String, String)> {
        match plan_filter(f).unwrap() {
            FilterPlan::Pushdown(c) => c,
            other => panic!("expected pushdown, got {other:?}"),
        }
    }
    fn kv(k: &str, v: &str) -> (String, String) {
        (k.into(), v.into())
    }

    #[test]
    fn eq_scalars_push_down_with_type_tags() {
        assert_eq!(pd(&Filter::eq("lang", "en")), vec![kv("lang", "s:en")]);
        assert_eq!(pd(&Filter::eq("year", 2021)), vec![kv("year", "n:2021")]);
        assert_eq!(pd(&Filter::eq("year", 2021.0)), vec![kv("year", "n:2021")]);
        assert_eq!(pd(&Filter::eq("flag", true)), vec![kv("flag", "b:true")]);
        assert_ne!(pd(&Filter::eq("a", "1")), pd(&Filter::eq("a", 1)));
    }

    #[test]
    fn and_is_flattened() {
        let f = Filter::and(vec![Filter::eq("a", 1), Filter::and(vec![Filter::eq("b", "x"), Filter::eq("c", false)])]);
        assert_eq!(pd(&f), vec![kv("a", "n:1"), kv("b", "s:x"), kv("c", "b:false")]);
        assert_eq!(pd(&Filter::and(vec![])), vec![]);
    }

    #[test]
    fn everything_else_is_unsupported_with_a_reason() {
        let unsupported = [
            Filter::Ne { field: "a".into(), value: json!(1) },
            Filter::In { field: "a".into(), values: vec![json!(1)] },
            Filter::Nin { field: "a".into(), values: vec![json!(1)] },
            Filter::Gt { field: "a".into(), value: 1.0 },
            Filter::Gte { field: "a".into(), value: 1.0 },
            Filter::Lt { field: "a".into(), value: 1.0 },
            Filter::Lte { field: "a".into(), value: 1.0 },
            Filter::Exists { field: "a".into() },
            Filter::Contains { field: "a".into(), value: json!("x") },
            Filter::or(vec![Filter::eq("a", 1)]),
            Filter::Not { filter: Box::new(Filter::eq("a", 1)) },
            Filter::eq("meta.score", 9),
            Filter::Eq { field: "a".into(), value: json!(null) },
            Filter::Eq { field: "a".into(), value: json!(["x"]) },
            Filter::Eq { field: "a".into(), value: json!({"k": 1}) },
            Filter::eq("a", "x".repeat(MAX_INDEXED_BYTES + 1)),
            Filter::and(vec![Filter::eq("a", 1), Filter::Exists { field: "b".into() }]),
        ];
        for f in unsupported {
            match plan_filter(&f).unwrap() {
                FilterPlan::Unsupported(r) => assert!(!r.is_empty()),
                other => panic!("{f:?} -> {other:?}"),
            }
        }
    }

    #[test]
    fn invalid_filters_are_validation_errors_even_inside_unsupported_shapes() {
        for bad in ["", "a..b", ".a", "a."] {
            for f in [Filter::eq(bad, 1), Filter::Exists { field: bad.into() }, Filter::or(vec![Filter::eq(bad, 1)])] {
                assert!(matches!(plan_filter(&f), Err(NexuraError::Validation(_))), "{bad}");
            }
        }
        assert!(matches!(plan_filter(&Filter::Gt { field: "a".into(), value: f64::NAN }), Err(NexuraError::Validation(_))));
        assert!(matches!(plan_filter(&Filter::Not { filter: Box::new(Filter::Lt { field: "a".into(), value: f64::INFINITY }) }), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn values_stay_data() {
        let evil = "x'; DROP TABLE t; --";
        assert_eq!(pd(&Filter::eq(evil, evil)), vec![kv(evil, &format!("s:{evil}"))]);
    }
}
