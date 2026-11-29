//! Translation of the portable [`Filter`] into MongoDB filter documents over the `metadata`
//! sub-document (field `a.b` becomes the path `metadata.a.b`).
//!
//! Two modes:
//!
//! * [`FilterMode::VectorSearch`]: the `filter` of `$vectorSearch`
//!   (<https://www.mongodb.com/docs/atlas/atlas-vector-search/vector-search-stage/>). Atlas supports
//!   only `$eq $ne $gt $gte $lt $lte $in $nin $exists $not $nor $and $or`, on fields declared as
//!   `filter` fields in the index, with boolean/date/objectId/number/string/UUID operands. Anything
//!   else is a [`NexuraError::Validation`] (including fields that were not declared).
//! * [`FilterMode::Query`]: an ordinary MQL query (used by `count_documents`), where the
//!   reference semantics can be reproduced exactly (`Exists` is `$ne: null`, `Contains` uses
//!   `$expr`).
//!
//! `Filter::Not` is `$nor: [..]` (MQL's `$not` is field-level only). Missing fields behave like the
//! reference for `Ne`/`Nin`/`Not` because MQL `$ne`, `$nin` and `$nor` match documents lacking the
//! field. Known differences in `VectorSearch` mode: `Exists` is `$exists: true` (an explicit
//! `null` also matches) and `Contains` is `$eq`, i.e. array membership or scalar equality (no
//! substring matching).

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Map, Value};

/// Which MongoDB dialect to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMode<'a> {
    /// `$vectorSearch.filter`; only the listed metadata fields may be referenced.
    VectorSearch {
        /// Metadata fields declared as filter fields in the search index.
        allowed_fields: &'a [String],
    },
    /// Plain MQL query.
    Query,
}

/// Translate `filter` into a filter document (`{}` matches everything).
pub fn to_mql_filter(filter: &Filter, mode: FilterMode<'_>) -> Result<Value> {
    translate(filter, mode)
}

fn path(field: &str, mode: FilterMode<'_>) -> Result<String> {
    if field.is_empty() || field.split('.').any(str::is_empty) || field.contains('\0') || field.split('.').any(|s| s.starts_with('$')) {
        return Err(NexuraError::validation(format!("MongoDB filter: invalid field name '{field}'")));
    }
    if let FilterMode::VectorSearch { allowed_fields } = mode {
        if !allowed_fields.iter().any(|f| f == field) {
            return Err(NexuraError::validation(format!(
                "MongoDB filter: field '{field}' is not a declared filter field of the vector search index; \
                 add it with MongoDbConfig::with_filter_fields before creating the collection"
            )));
        }
    }
    Ok(format!("metadata.{field}"))
}

fn scalar(field: &str, v: &Value) -> Result<Value> {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Ok(v.clone()),
        other => Err(NexuraError::validation(format!(
            "MongoDB filter: cannot compare '{field}' with {} (only strings, numbers and booleans)",
            match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            }
        ))),
    }
}

fn number(n: f64) -> Result<Value> {
    serde_json::Number::from_f64(n).map(Value::Number).ok_or_else(|| NexuraError::validation("MongoDB filter: non-finite number"))
}

fn one(path: String, op: &str, v: Value) -> Value {
    let mut inner = Map::new();
    inner.insert(op.into(), v);
    let mut m = Map::new();
    m.insert(path, Value::Object(inner));
    Value::Object(m)
}

fn list(field: &str, values: &[Value]) -> Result<Value> {
    Ok(Value::Array(values.iter().map(|v| scalar(field, v)).collect::<Result<Vec<_>>>()?))
}

fn translate(f: &Filter, mode: FilterMode<'_>) -> Result<Value> {
    Ok(match f {
        Filter::Eq { field, value } => {
            let p = path(field, mode)?;
            match (value, mode) {
                (Value::Null, FilterMode::Query) => one(p, "$type", json!("null")),
                _ => one(p, "$eq", scalar(field, value)?),
            }
        }
        Filter::Ne { field, value } => {
            let p = path(field, mode)?;
            match (value, mode) {
                // reference: only an explicit null equals null, so "not equal" includes missing fields
                (Value::Null, FilterMode::Query) => json!({"$nor": [one(p, "$type", json!("null"))]}),
                _ => one(p, "$ne", scalar(field, value)?),
            }
        }
        Filter::In { field, values } => one(path(field, mode)?, "$in", list(field, values)?),
        Filter::Nin { field, values } => one(path(field, mode)?, "$nin", list(field, values)?),
        Filter::Gt { field, value } => one(path(field, mode)?, "$gt", number(*value)?),
        Filter::Gte { field, value } => one(path(field, mode)?, "$gte", number(*value)?),
        Filter::Lt { field, value } => one(path(field, mode)?, "$lt", number(*value)?),
        Filter::Lte { field, value } => one(path(field, mode)?, "$lte", number(*value)?),
        Filter::Exists { field } => {
            let p = path(field, mode)?;
            match mode {
                FilterMode::VectorSearch { .. } => one(p, "$exists", json!(true)),
                FilterMode::Query => one(p, "$ne", Value::Null),
            }
        }
        Filter::Contains { field, value } => {
            let p = path(field, mode)?;
            let v = scalar(field, value)?;
            match mode {
                FilterMode::VectorSearch { .. } => one(p, "$eq", v),
                FilterMode::Query => {
                    let var = format!("${p}");
                    let substring = match &v {
                        Value::String(_) => json!({"$cond": [
                            {"$eq": [{"$type": var.clone()}, "string"]},
                            {"$gte": [{"$indexOfCP": [var.clone(), v.clone()]}, 0]},
                            false
                        ]}),
                        _ => json!(false),
                    };
                    json!({"$expr": {"$cond": [{"$isArray": var.clone()}, {"$in": [v, var]}, substring]}})
                }
            }
        }
        Filter::And { filters } => {
            let parts = filters.iter().map(|x| translate(x, mode)).collect::<Result<Vec<_>>>()?;
            match parts.len() {
                0 => json!({}),
                1 => parts.into_iter().next().expect("one"),
                _ => json!({"$and": parts}),
            }
        }
        Filter::Or { filters } => {
            let parts = filters.iter().map(|x| translate(x, mode)).collect::<Result<Vec<_>>>()?;
            match (parts.len(), mode) {
                (0, FilterMode::Query) => json!({"_id": {"$in": []}}),
                (0, FilterMode::VectorSearch { .. }) => {
                    return Err(NexuraError::validation("MongoDB filter: an empty 'or' cannot be expressed as a $vectorSearch filter"));
                }
                (1, _) => parts.into_iter().next().expect("one"),
                _ => json!({"$or": parts}),
            }
        }
        Filter::Not { filter } => json!({"$nor": [translate(filter, mode)?]}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed() -> Vec<String> {
        ["lang", "year", "flag", "meta.score", "tags", "note", "a", "b"].iter().map(|s| s.to_string()).collect()
    }
    fn vs(f: &Filter) -> Value {
        to_mql_filter(f, FilterMode::VectorSearch { allowed_fields: &allowed() }).unwrap()
    }
    fn q(f: &Filter) -> Value {
        to_mql_filter(f, FilterMode::Query).unwrap()
    }

    #[test]
    fn comparison_operators() {
        assert_eq!(vs(&Filter::eq("lang", "en")), json!({"metadata.lang": {"$eq": "en"}}));
        assert_eq!(vs(&Filter::eq("flag", true)), json!({"metadata.flag": {"$eq": true}}));
        assert_eq!(vs(&Filter::eq("meta.score", 9)), json!({"metadata.meta.score": {"$eq": 9}}));
        assert_eq!(vs(&Filter::Ne { field: "lang".into(), value: json!("en") }), json!({"metadata.lang": {"$ne": "en"}}));
        assert_eq!(
            vs(&Filter::In { field: "lang".into(), values: vec![json!("fr"), json!("de")] }),
            json!({"metadata.lang": {"$in": ["fr", "de"]}})
        );
        assert_eq!(vs(&Filter::Nin { field: "year".into(), values: vec![json!(2020)] }), json!({"metadata.year": {"$nin": [2020]}}));
        assert_eq!(vs(&Filter::Gt { field: "year".into(), value: 2020.0 }), json!({"metadata.year": {"$gt": 2020.0}}));
        assert_eq!(vs(&Filter::Gte { field: "year".into(), value: 2020.0 }), json!({"metadata.year": {"$gte": 2020.0}}));
        assert_eq!(vs(&Filter::Lt { field: "year".into(), value: 1.5 }), json!({"metadata.year": {"$lt": 1.5}}));
        assert_eq!(vs(&Filter::Lte { field: "year".into(), value: 1.5 }), json!({"metadata.year": {"$lte": 1.5}}));
    }

    #[test]
    fn exists_and_contains_per_mode() {
        assert_eq!(vs(&Filter::Exists { field: "tags".into() }), json!({"metadata.tags": {"$exists": true}}));
        assert_eq!(q(&Filter::Exists { field: "tags".into() }), json!({"metadata.tags": {"$ne": null}}));
        assert_eq!(vs(&Filter::Contains { field: "tags".into(), value: json!("b") }), json!({"metadata.tags": {"$eq": "b"}}));
        let c = q(&Filter::Contains { field: "tags".into(), value: json!("b") });
        assert_eq!(c["$expr"]["$cond"][0], json!({"$isArray": "$metadata.tags"}));
        assert_eq!(c["$expr"]["$cond"][1], json!({"$in": ["b", "$metadata.tags"]}));
        assert_eq!(c["$expr"]["$cond"][2]["$cond"][1], json!({"$gte": [{"$indexOfCP": ["$metadata.tags", "b"]}, 0]}));
        let n = q(&Filter::Contains { field: "tags".into(), value: json!(5) });
        assert_eq!(n["$expr"]["$cond"][2], json!(false));
    }

    #[test]
    fn boolean_combinators() {
        let f = Filter::and(vec![
            Filter::or(vec![Filter::eq("a", 1), Filter::eq("b", 2)]),
            Filter::Not { filter: Box::new(Filter::eq("lang", "x")) },
        ]);
        assert_eq!(
            vs(&f),
            json!({"$and": [
                {"$or": [{"metadata.a": {"$eq": 1}}, {"metadata.b": {"$eq": 2}}]},
                {"$nor": [{"metadata.lang": {"$eq": "x"}}]}
            ]})
        );
        assert_eq!(vs(&Filter::and(vec![])), json!({}));
        assert_eq!(vs(&Filter::and(vec![Filter::eq("a", 1)])), json!({"metadata.a": {"$eq": 1}}));
        assert_eq!(vs(&Filter::or(vec![Filter::eq("a", 1)])), json!({"metadata.a": {"$eq": 1}}));
        assert_eq!(q(&Filter::or(vec![])), json!({"_id": {"$in": []}}));
    }

    #[test]
    fn null_equality_only_in_query_mode() {
        assert_eq!(q(&Filter::Eq { field: "note".into(), value: Value::Null }), json!({"metadata.note": {"$type": "null"}}));
        assert_eq!(
            q(&Filter::Ne { field: "note".into(), value: Value::Null }),
            json!({"$nor": [{"metadata.note": {"$type": "null"}}]})
        );
        let err = to_mql_filter(&Filter::Eq { field: "note".into(), value: Value::Null }, FilterMode::VectorSearch { allowed_fields: &allowed() }).unwrap_err();
        assert!(matches!(err, NexuraError::Validation(_)));
    }

    #[test]
    fn vector_search_requires_declared_fields() {
        let err = to_mql_filter(&Filter::eq("undeclared", 1), FilterMode::VectorSearch { allowed_fields: &allowed() }).unwrap_err();
        assert!(matches!(&err, NexuraError::Validation(m) if m.contains("with_filter_fields")), "{err}");
        // query mode has no such restriction
        assert_eq!(q(&Filter::eq("undeclared", 1)), json!({"metadata.undeclared": {"$eq": 1}}));
        assert!(to_mql_filter(&Filter::or(vec![]), FilterMode::VectorSearch { allowed_fields: &allowed() }).is_err());
    }

    #[test]
    fn validation_errors() {
        for f in [
            Filter::eq("a", json!([1])),
            Filter::eq("a", json!({"x": 1})),
            Filter::Ne { field: "a".into(), value: Value::Null },
            Filter::In { field: "a".into(), values: vec![json!(null)] },
            Filter::Contains { field: "a".into(), value: json!([1]) },
            Filter::eq("", 1),
            Filter::eq("a..b", 1),
            Filter::eq("$where", 1),
            Filter::eq("a.$b", 1),
            Filter::Gt { field: "a".into(), value: f64::NAN },
        ] {
            let r = to_mql_filter(&f, FilterMode::VectorSearch { allowed_fields: &allowed() });
            assert!(matches!(r, Err(NexuraError::Validation(_))), "{f:?}: {r:?}");
        }
        assert!(to_mql_filter(&Filter::eq("$where", 1), FilterMode::Query).is_err());
    }
}
