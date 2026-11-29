//! Translation of the portable [`Filter`] into Pinecone's metadata filter language.
//!
//! Reference: <https://docs.pinecone.io/guides/search/filter-by-metadata> (operators `$eq $ne $gt
//! $gte $lt $lte $in $nin $exists $and $or`; list-valued metadata matches when any element
//! matches).
//!
//! Pinecone metadata is flat, so the store writes each scalar (and string-array) metadata value
//! under the key `m.<dotted.path>`; field `a.b` therefore filters on the key `m.a.b`. Arrays that
//! are not all strings, empty arrays and nulls are not filterable (they are kept only in the
//! round-trip blob).
//!
//! `$not` is deliberately not used because the docs do not say whether it matches records without
//! the field. Negations are pushed down to the leaves and written as "complement OR field absent",
//! which agrees with [`Filter::matches`] whichever way `$ne`/`$nin` treat missing fields:
//! `Ne` is `{$or: [{k: {$ne: v}}, {k: {$exists: false}}]}`. `{$exists: false}` is assumed to be
//! accepted (the docs only show `true`).
//!
//! * `Contains` becomes `$eq` (array membership); Pinecone has no substring operator, so for a
//!   string field it is equality only. Boolean `contains` is rejected (lists of booleans cannot
//!   be stored).
//! * `in`/`nin` accept strings and numbers only.
//! * Rejected with a validation error: null/array/object operands, empty `in`/`nin`/`and`/`or`.

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Value};

/// Metadata key under which `field` is stored for filtering.
pub(crate) fn key(field: &str) -> String {
    format!("m.{field}")
}

fn scalar(field: &str, v: &Value) -> Result<Value> {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Ok(v.clone()),
        other => Err(NexuraError::validation(format!(
            "Pinecone filter: cannot compare '{field}' with {} (only strings, numbers and booleans)",
            match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            }
        ))),
    }
}

fn str_or_num(field: &str, v: &Value, what: &str) -> Result<Value> {
    match v {
        Value::String(_) | Value::Number(_) => Ok(v.clone()),
        _ => Err(NexuraError::validation(format!("Pinecone filter: {what} on '{field}' supports strings and numbers only"))),
    }
}

fn leaf(field: &str, op: &str, v: Value) -> Value {
    json!({ key(field): { op: v } })
}

fn absent(field: &str) -> Value {
    leaf(field, "$exists", json!(false))
}

fn or_absent(field: &str, positive: Value) -> Value {
    json!({"$or": [positive, absent(field)]})
}

fn list(field: &str, values: &[Value]) -> Result<Vec<Value>> {
    if values.is_empty() {
        return Err(NexuraError::validation(format!("Pinecone filter: 'in'/'nin' on {field} needs at least one value")));
    }
    values.iter().map(|v| str_or_num(field, v, "in/nin")).collect()
}

fn group(op: &str, filters: &[Filter], neg: bool) -> Result<Value> {
    if filters.is_empty() {
        return Err(NexuraError::validation(format!("Pinecone filter: empty '{op}' is unsupported")));
    }
    let joined = if (op == "$and") != neg { "$and" } else { "$or" };
    let parts = filters.iter().map(|f| expr(f, neg)).collect::<Result<Vec<_>>>()?;
    Ok(if parts.len() == 1 { parts.into_iter().next().expect("one") } else { json!({ joined: parts }) })
}

fn cmp(field: &str, op: &str, inverse: &str, n: f64, neg: bool) -> Value {
    if neg { or_absent(field, leaf(field, inverse, json!(n))) } else { leaf(field, op, json!(n)) }
}

fn expr(f: &Filter, neg: bool) -> Result<Value> {
    Ok(match f {
        Filter::Eq { field, value } => {
            let v = scalar(field, value)?;
            if neg { or_absent(field, leaf(field, "$ne", v)) } else { leaf(field, "$eq", v) }
        }
        Filter::Ne { field, value } => return expr(&Filter::Eq { field: field.clone(), value: value.clone() }, !neg),
        Filter::In { field, values } => {
            let vs = Value::Array(list(field, values)?);
            if neg { or_absent(field, leaf(field, "$nin", vs)) } else { leaf(field, "$in", vs) }
        }
        Filter::Nin { field, values } => return expr(&Filter::In { field: field.clone(), values: values.clone() }, !neg),
        Filter::Gt { field, value } => cmp(field, "$gt", "$lte", *value, neg),
        Filter::Gte { field, value } => cmp(field, "$gte", "$lt", *value, neg),
        Filter::Lt { field, value } => cmp(field, "$lt", "$gte", *value, neg),
        Filter::Lte { field, value } => cmp(field, "$lte", "$gt", *value, neg),
        Filter::Exists { field } => {
            if neg { absent(field) } else { leaf(field, "$exists", json!(true)) }
        }
        Filter::Contains { field, value } => {
            let v = str_or_num(field, value, "contains")?;
            if neg { or_absent(field, leaf(field, "$nin", json!([v]))) } else { leaf(field, "$eq", v) }
        }
        Filter::And { filters } => group("$and", filters, neg)?,
        Filter::Or { filters } => group("$or", filters, neg)?,
        Filter::Not { filter } => return expr(filter, !neg),
    })
}

/// Translate `f` into a Pinecone `filter` object.
pub fn to_pinecone_filter(f: &Filter) -> Result<Value> {
    expr(f, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(f: &Filter) -> Value {
        to_pinecone_filter(f).unwrap()
    }

    #[test]
    fn leaves() {
        assert_eq!(t(&Filter::eq("lang", "en")), json!({"m.lang": {"$eq": "en"}}));
        assert_eq!(t(&Filter::eq("meta.score", 9)), json!({"m.meta.score": {"$eq": 9}}));
        assert_eq!(t(&Filter::eq("flag", true)), json!({"m.flag": {"$eq": true}}));
        assert_eq!(t(&Filter::Gte { field: "y".into(), value: 2020.0 }), json!({"m.y": {"$gte": 2020.0}}));
        assert_eq!(
            t(&Filter::In { field: "l".into(), values: vec![json!("a"), json!(2)] }),
            json!({"m.l": {"$in": ["a", 2]}})
        );
        assert_eq!(t(&Filter::Exists { field: "x".into() }), json!({"m.x": {"$exists": true}}));
        assert_eq!(t(&Filter::Contains { field: "tags".into(), value: json!("b") }), json!({"m.tags": {"$eq": "b"}}));
    }

    #[test]
    fn negations_are_complement_or_absent() {
        assert_eq!(
            t(&Filter::Ne { field: "l".into(), value: json!("en") }),
            json!({"$or": [{"m.l": {"$ne": "en"}}, {"m.l": {"$exists": false}}]})
        );
        assert_eq!(
            t(&Filter::Nin { field: "l".into(), values: vec![json!("en")] }),
            json!({"$or": [{"m.l": {"$nin": ["en"]}}, {"m.l": {"$exists": false}}]})
        );
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::Gt { field: "y".into(), value: 1.0 }) }),
            json!({"$or": [{"m.y": {"$lte": 1.0}}, {"m.y": {"$exists": false}}]})
        );
        assert_eq!(t(&Filter::Not { filter: Box::new(Filter::Exists { field: "m".into() }) }), json!({"m.m": {"$exists": false}}));
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::Contains { field: "tags".into(), value: json!("a") }) }),
            json!({"$or": [{"m.tags": {"$nin": ["a"]}}, {"m.tags": {"$exists": false}}]})
        );
        // De Morgan: not(or(a, exists b)) = and(not a, not exists b)
        let f = Filter::Not { filter: Box::new(Filter::or(vec![Filter::eq("a", 1), Filter::Exists { field: "b".into() }])) };
        assert_eq!(
            t(&f),
            json!({"$and": [{"$or": [{"m.a": {"$ne": 1}}, {"m.a": {"$exists": false}}]}, {"m.b": {"$exists": false}}]})
        );
        assert_eq!(t(&Filter::Not { filter: Box::new(Filter::Not { filter: Box::new(Filter::eq("a", 1)) }) }), json!({"m.a": {"$eq": 1}}));
        assert_eq!(
            t(&Filter::and(vec![Filter::eq("a", 1), Filter::eq("b", 2)])),
            json!({"$and": [{"m.a": {"$eq": 1}}, {"m.b": {"$eq": 2}}]})
        );
    }

    #[test]
    fn unsupported_are_validation_errors() {
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::In { field: "a".into(), values: vec![] },
            Filter::In { field: "a".into(), values: vec![json!(true)] },
            Filter::and(vec![]),
            Filter::or(vec![]),
            Filter::Contains { field: "a".into(), value: json!(true) },
        ] {
            assert!(matches!(to_pinecone_filter(&f), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
