//! Translation of the portable [`Filter`] into Qdrant filter JSON.
//!
//! Reference: <https://api.qdrant.tech/api-reference/search/query-points> (`filter` with
//! `must` / `should` / `must_not`; conditions `match` value/any/text, `range`, `is_empty`).
//!
//! Metadata lives under the `metadata` payload key, so field `a.b` becomes key `metadata.a.b`
//! (Qdrant resolves dotted keys through nested objects natively).

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Value};

fn key(field: &str) -> String {
    format!("metadata.{field}")
}

fn num_cond(field: &str, n: f64) -> Value {
    json!({"key": key(field), "range": {"gte": n, "lte": n}})
}

/// Equality condition. Numbers use a degenerate range so `1` and `1.0` agree with
/// `Filter::matches`; strings and booleans use exact `match`.
fn eq_cond(field: &str, v: &Value) -> Result<Value> {
    match v {
        Value::String(_) | Value::Bool(_) => Ok(json!({"key": key(field), "match": {"value": v}})),
        Value::Number(n) => Ok(num_cond(field, n.as_f64().unwrap_or(f64::NAN))),
        other => Err(NexuraError::validation(format!("Qdrant cannot match {field} against {}", kind(other)))),
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
        _ => "a scalar",
    }
}

fn in_filter(field: &str, values: &[Value]) -> Result<Value> {
    if values.is_empty() {
        return Err(NexuraError::validation(format!("Qdrant filter: 'in' on {field} needs at least one value")));
    }
    if values.iter().all(Value::is_string) || values.iter().all(|v| v.is_i64() || v.is_u64()) {
        return Ok(json!({"key": key(field), "match": {"any": values}}));
    }
    let conds = values.iter().map(|v| eq_cond(field, v)).collect::<Result<Vec<_>>>()?;
    Ok(json!({"should": conds}))
}

fn range(field: &str, op: &str, v: f64) -> Value {
    json!({"must": [{"key": key(field), "range": {op: v}}]})
}

/// Translate `f` into a Qdrant `filter` object.
///
/// Semantics follow [`Filter::matches`]: `Ne`/`Nin` also match records lacking the field,
/// `Exists` means present and not null/empty, `Contains` matches array membership or (for strings)
/// substring. Errors (validation) for values Qdrant cannot match (null/array/object operands),
/// an empty `in` list, or an empty `or`.
pub fn to_qdrant_filter(f: &Filter) -> Result<Value> {
    Ok(match f {
        Filter::Eq { field, value } => json!({"must": [eq_cond(field, value)?]}),
        Filter::Ne { field, value } => json!({"must_not": [eq_cond(field, value)?]}),
        Filter::In { field, values } => {
            let c = in_filter(field, values)?;
            if c.get("should").is_some() { c } else { json!({"must": [c]}) }
        }
        Filter::Nin { field, values } => {
            if values.is_empty() {
                json!({})
            } else {
                json!({"must_not": [in_filter(field, values)?]})
            }
        }
        Filter::Gt { field, value } => range(field, "gt", *value),
        Filter::Gte { field, value } => range(field, "gte", *value),
        Filter::Lt { field, value } => range(field, "lt", *value),
        Filter::Lte { field, value } => range(field, "lte", *value),
        Filter::Exists { field } => json!({"must_not": [{"is_empty": {"key": key(field)}}]}),
        Filter::Contains { field, value } => match value {
            Value::String(s) => json!({"should": [
                {"key": key(field), "match": {"value": s}},
                {"key": key(field), "match": {"text": s}}
            ]}),
            other => json!({"must": [eq_cond(field, other)?]}),
        },
        Filter::And { filters } => {
            if filters.is_empty() {
                json!({})
            } else {
                json!({"must": filters.iter().map(to_qdrant_filter).collect::<Result<Vec<_>>>()?})
            }
        }
        Filter::Or { filters } => {
            if filters.is_empty() {
                return Err(NexuraError::validation("Qdrant filter: empty 'or' matches nothing and cannot be expressed"));
            }
            json!({"should": filters.iter().map(to_qdrant_filter).collect::<Result<Vec<_>>>()?})
        }
        Filter::Not { filter } => json!({"must_not": [to_qdrant_filter(filter)?]}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves() {
        assert_eq!(to_qdrant_filter(&Filter::eq("lang", "en")).unwrap(), json!({"must":[{"key":"metadata.lang","match":{"value":"en"}}]}));
        assert_eq!(to_qdrant_filter(&Filter::eq("ok", true)).unwrap(), json!({"must":[{"key":"metadata.ok","match":{"value":true}}]}));
        assert_eq!(
            to_qdrant_filter(&Filter::eq("a.b", 3)).unwrap(),
            json!({"must":[{"key":"metadata.a.b","range":{"gte":3.0,"lte":3.0}}]})
        );
        assert_eq!(
            to_qdrant_filter(&Filter::Ne { field: "k".into(), value: json!("x") }).unwrap(),
            json!({"must_not":[{"key":"metadata.k","match":{"value":"x"}}]})
        );
        assert_eq!(
            to_qdrant_filter(&Filter::In { field: "k".into(), values: vec![json!("a"), json!("b")] }).unwrap(),
            json!({"must":[{"key":"metadata.k","match":{"any":["a","b"]}}]})
        );
        assert_eq!(
            to_qdrant_filter(&Filter::Nin { field: "k".into(), values: vec![json!(1), json!(2)] }).unwrap(),
            json!({"must_not":[{"key":"metadata.k","match":{"any":[1,2]}}]})
        );
        assert_eq!(to_qdrant_filter(&Filter::Nin { field: "k".into(), values: vec![] }).unwrap(), json!({}));
        assert_eq!(to_qdrant_filter(&Filter::Gt { field: "y".into(), value: 2.5 }).unwrap(), json!({"must":[{"key":"metadata.y","range":{"gt":2.5}}]}));
        assert_eq!(to_qdrant_filter(&Filter::Lte { field: "y".into(), value: 2.0 }).unwrap(), json!({"must":[{"key":"metadata.y","range":{"lte":2.0}}]}));
        assert_eq!(to_qdrant_filter(&Filter::Gte { field: "y".into(), value: 1.0 }).unwrap(), json!({"must":[{"key":"metadata.y","range":{"gte":1.0}}]}));
        assert_eq!(to_qdrant_filter(&Filter::Lt { field: "y".into(), value: 1.0 }).unwrap(), json!({"must":[{"key":"metadata.y","range":{"lt":1.0}}]}));
        assert_eq!(to_qdrant_filter(&Filter::Exists { field: "z".into() }).unwrap(), json!({"must_not":[{"is_empty":{"key":"metadata.z"}}]}));
    }

    #[test]
    fn mixed_in_and_contains() {
        assert_eq!(
            to_qdrant_filter(&Filter::In { field: "k".into(), values: vec![json!("a"), json!(2)] }).unwrap(),
            json!({"should":[{"key":"metadata.k","match":{"value":"a"}},{"key":"metadata.k","range":{"gte":2.0,"lte":2.0}}]})
        );
        assert_eq!(
            to_qdrant_filter(&Filter::Contains { field: "t".into(), value: json!("b") }).unwrap(),
            json!({"should":[{"key":"metadata.t","match":{"value":"b"}},{"key":"metadata.t","match":{"text":"b"}}]})
        );
        assert_eq!(
            to_qdrant_filter(&Filter::Contains { field: "t".into(), value: json!(true) }).unwrap(),
            json!({"must":[{"key":"metadata.t","match":{"value":true}}]})
        );
    }

    #[test]
    fn boolean_composition() {
        let f = Filter::and(vec![
            Filter::or(vec![Filter::eq("a", "x"), Filter::eq("a", "y")]),
            Filter::Not { filter: Box::new(Filter::eq("b", "z")) },
        ]);
        assert_eq!(
            to_qdrant_filter(&f).unwrap(),
            json!({"must":[
                {"should":[
                    {"must":[{"key":"metadata.a","match":{"value":"x"}}]},
                    {"must":[{"key":"metadata.a","match":{"value":"y"}}]}
                ]},
                {"must_not":[{"must":[{"key":"metadata.b","match":{"value":"z"}}]}]}
            ]})
        );
        assert_eq!(to_qdrant_filter(&Filter::and(vec![])).unwrap(), json!({}));
    }

    #[test]
    fn unsupported_inputs_are_validation_errors() {
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::In { field: "a".into(), values: vec![] },
            Filter::or(vec![]),
        ] {
            assert!(matches!(to_qdrant_filter(&f), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
