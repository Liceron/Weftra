//! Translation of the portable [`Filter`] into Astra DB Data API collection filters.
//!
//! Operators (<https://docs.datastax.com/en/astra-db-serverless/api-reference/filter-operator-collections.html>):
//! `$eq $ne $in $nin $gt $gte $lt $lte $exists $all $size $and $or $not`.
//!
//! Metadata lives under the `metadata` document key, so field `a.b` becomes the path
//! `metadata.a.b`; a literal `&` inside a key segment is escaped as `&&` (the Data API escape
//! character). Semantics notes:
//!
//! * `Ne` / `Nin` / `Not` use `$not`, which returns every document that does not match (including
//!   documents lacking the field), agreeing with [`Filter::matches`].
//! * `Contains` becomes `$in: [value]`, i.e. array-membership; the Data API has no substring
//!   operator for collections, so a string field is only matched by *equality*. Callers needing
//!   substring search must filter client-side.
//! * `Exists` is `$exists: true`. The Data API also reports `null` values as existing, so the
//!   store never persists `null` metadata values (see the crate README).
//! * Operands that cannot be compared (null, arrays, objects), empty `in`/`or` lists and `not` of
//!   a match-everything filter are rejected with a validation error.

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Value};

fn path(field: &str) -> String {
    let escaped: Vec<String> = field.split('.').map(|s| s.replace('&', "&&")).collect();
    format!("metadata.{}", escaped.join("."))
}

fn scalar(field: &str, v: &Value) -> Result<Value> {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Ok(v.clone()),
        other => Err(NexuraError::validation(format!(
            "Astra filter: cannot compare '{field}' with {} (only strings, numbers and booleans)",
            match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            }
        ))),
    }
}

fn leaf(field: &str, op: &str, v: Value) -> Value {
    json!({ path(field): { op: v } })
}

fn list(field: &str, op: &str, values: &[Value]) -> Result<Value> {
    if values.is_empty() {
        return Err(NexuraError::validation(format!("Astra filter: '{op}' on {field} needs at least one value")));
    }
    let vs = values.iter().map(|v| scalar(field, v)).collect::<Result<Vec<_>>>()?;
    Ok(leaf(field, op, Value::Array(vs)))
}

fn join(op: &str, filters: &[Filter]) -> Result<Option<Value>> {
    let mut parts = Vec::new();
    for f in filters {
        match convert(f)? {
            Some(v) => parts.push(v),
            // a match-everything child
            None if op == "$or" => return Ok(None),
            None => {}
        }
    }
    Ok(match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(json!({ op: parts })),
    })
}

fn convert(f: &Filter) -> Result<Option<Value>> {
    Ok(Some(match f {
        Filter::Eq { field, value } => leaf(field, "$eq", scalar(field, value)?),
        Filter::Ne { field, value } => json!({"$not": leaf(field, "$eq", scalar(field, value)?)}),
        Filter::In { field, values } => list(field, "$in", values)?,
        Filter::Nin { field, values } => {
            if values.is_empty() {
                return Ok(None);
            }
            json!({"$not": list(field, "$in", values)?})
        }
        Filter::Gt { field, value } => leaf(field, "$gt", json!(value)),
        Filter::Gte { field, value } => leaf(field, "$gte", json!(value)),
        Filter::Lt { field, value } => leaf(field, "$lt", json!(value)),
        Filter::Lte { field, value } => leaf(field, "$lte", json!(value)),
        Filter::Exists { field } => leaf(field, "$exists", json!(true)),
        Filter::Contains { field, value } => leaf(field, "$in", json!([scalar(field, value)?])),
        Filter::And { filters } => return join("$and", filters),
        Filter::Or { filters } => {
            if filters.is_empty() {
                return Err(NexuraError::validation("Astra filter: 'or' needs at least one filter"));
            }
            return join("$or", filters);
        }
        Filter::Not { filter } => match convert(filter)? {
            Some(v) => json!({"$not": v}),
            None => return Err(NexuraError::validation("Astra filter: 'not' of a match-everything filter is unsupported")),
        },
    }))
}

/// Translate `f` into a Data API `filter` object; `None` when the filter matches everything.
pub fn to_astra_filter(f: &Filter) -> Result<Option<Value>> {
    convert(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(f: &Filter) -> Value {
        to_astra_filter(f).unwrap().unwrap()
    }

    #[test]
    fn comparisons_and_paths() {
        assert_eq!(t(&Filter::eq("lang", "en")), json!({"metadata.lang": {"$eq": "en"}}));
        assert_eq!(t(&Filter::eq("meta.a&b", 5)), json!({"metadata.meta.a&&b": {"$eq": 5}}));
        assert_eq!(t(&Filter::Gte { field: "y".into(), value: 2020.0 }), json!({"metadata.y": {"$gte": 2020.0}}));
        assert_eq!(t(&Filter::Exists { field: "x".into() }), json!({"metadata.x": {"$exists": true}}));
        assert_eq!(
            t(&Filter::In { field: "l".into(), values: vec![json!("a"), json!("b")] }),
            json!({"metadata.l": {"$in": ["a", "b"]}})
        );
        assert_eq!(
            t(&Filter::Contains { field: "tags".into(), value: json!("b") }),
            json!({"metadata.tags": {"$in": ["b"]}})
        );
    }

    #[test]
    fn negation_and_logic() {
        assert_eq!(
            t(&Filter::Ne { field: "l".into(), value: json!("en") }),
            json!({"$not": {"metadata.l": {"$eq": "en"}}})
        );
        assert_eq!(
            t(&Filter::Nin { field: "l".into(), values: vec![json!(1)] }),
            json!({"$not": {"metadata.l": {"$in": [1]}}})
        );
        let f = Filter::and(vec![Filter::eq("a", 1), Filter::Not { filter: Box::new(Filter::or(vec![Filter::eq("b", 2), Filter::eq("c", 3)])) }]);
        assert_eq!(
            t(&f),
            json!({"$and": [{"metadata.a": {"$eq": 1}}, {"$not": {"$or": [{"metadata.b": {"$eq": 2}}, {"metadata.c": {"$eq": 3}}]}}]})
        );
        assert_eq!(to_astra_filter(&Filter::and(vec![])).unwrap(), None);
        assert_eq!(to_astra_filter(&Filter::Nin { field: "a".into(), values: vec![] }).unwrap(), None);
        assert_eq!(to_astra_filter(&Filter::or(vec![Filter::eq("a", 1), Filter::and(vec![])])).unwrap(), None);
    }

    #[test]
    fn unsupported_are_validation_errors() {
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::In { field: "a".into(), values: vec![] },
            Filter::or(vec![]),
            Filter::Not { filter: Box::new(Filter::and(vec![])) },
            Filter::Contains { field: "a".into(), value: json!({"x": 1}) },
        ] {
            assert!(matches!(to_astra_filter(&f), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
