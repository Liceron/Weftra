//! Translation of the portable [`Filter`] into Milvus boolean expression strings.
//!
//! Expression syntax: <https://milvus.io/docs/boolean.md> (`== != > >= < <=`, `in`, `not in`,
//! `and`, `or`, `not`, `like`, `json_contains`) and JSON key access
//! <https://milvus.io/docs/json-field-overview.md> (`metadata["a"]["b"]`). Metadata is stored in
//! the JSON field `metadata`, so field `a.b` becomes `metadata["a"]["b"]`.
//!
//! Every string (including key names) is rendered as a JSON string literal, so values can never
//! break out of the expression.
//!
//! Missing-key semantics: Milvus follows SQL-style three-valued logic, where comparisons against a
//! missing key are unknown. To agree with [`Filter::matches`], negations are pushed down to the
//! leaves and written with an explicit null test, e.g. `Ne` is
//! `(metadata["a"] is null or metadata["a"] != "x")`. `is null` / `is not null` on JSON keys is
//! used for `Exists` as well; the documentation pages fetched while writing this did not confirm
//! that syntax for JSON keys (it needs a recent Milvus, 2.5+), so a server that rejects it
//! surfaces a provider error rather than silently different results.
//!
//! Rejected with a validation error: null/array/object operands, empty `in`/`nin`/`and`/`or`
//! lists, and `contains` substrings containing `%`, `_` or `\` (the `like` wildcards).

use nexura_core::{Filter, NexuraError, Result};
use serde_json::Value;

fn path(field: &str) -> String {
    let mut s = String::from("metadata");
    for seg in field.split('.') {
        s.push('[');
        s.push_str(&Value::String(seg.to_string()).to_string());
        s.push(']');
    }
    s
}

fn lit(field: &str, v: &Value) -> Result<String> {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Ok(v.to_string()),
        other => Err(NexuraError::validation(format!(
            "Milvus filter: cannot compare '{field}' with {} (only strings, numbers and booleans)",
            match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            }
        ))),
    }
}

fn num(n: f64) -> Result<String> {
    serde_json::Number::from_f64(n).map(|x| x.to_string()).ok_or_else(|| NexuraError::validation("Milvus filter: non-finite number"))
}

fn list(field: &str, values: &[Value]) -> Result<String> {
    if values.is_empty() {
        return Err(NexuraError::validation(format!("Milvus filter: 'in'/'nin' on {field} needs at least one value")));
    }
    let items = values.iter().map(|v| lit(field, v)).collect::<Result<Vec<_>>>()?;
    Ok(format!("[{}]", items.join(", ")))
}

fn contains(field: &str, value: &Value) -> Result<String> {
    let p = path(field);
    let l = lit(field, value)?;
    match value {
        Value::String(s) => {
            if s.contains(['%', '_', '\\']) {
                return Err(NexuraError::validation(format!(
                    "Milvus filter: 'contains' substring on {field} may not contain '%', '_' or '\\'"
                )));
            }
            Ok(format!("(json_contains({p}, {l}) or {p} like {})", Value::String(format!("%{s}%"))))
        }
        _ => Ok(format!("json_contains({p}, {l})")),
    }
}

fn group(op: &str, filters: &[Filter], negate: bool) -> Result<String> {
    if filters.is_empty() {
        return Err(NexuraError::validation(format!("Milvus filter: empty '{op}' is unsupported")));
    }
    // De Morgan when negated
    let joiner = if (op == "and") != negate { "and" } else { "or" };
    let parts = filters.iter().map(|f| expr(f, negate)).collect::<Result<Vec<_>>>()?;
    Ok(format!("({})", parts.join(&format!(" {joiner} "))))
}

fn expr(f: &Filter, neg: bool) -> Result<String> {
    Ok(match f {
        Filter::Eq { field, value } => {
            let (p, l) = (path(field), lit(field, value)?);
            if neg { format!("({p} is null or {p} != {l})") } else { format!("{p} == {l}") }
        }
        Filter::Ne { field, value } => return expr(&Filter::Eq { field: field.clone(), value: value.clone() }, !neg),
        Filter::In { field, values } => {
            let (p, l) = (path(field), list(field, values)?);
            if neg { format!("({p} is null or {p} not in {l})") } else { format!("{p} in {l}") }
        }
        Filter::Nin { field, values } => return expr(&Filter::In { field: field.clone(), values: values.clone() }, !neg),
        Filter::Gt { field, value } => cmp(field, ">", "<=", *value, neg)?,
        Filter::Gte { field, value } => cmp(field, ">=", "<", *value, neg)?,
        Filter::Lt { field, value } => cmp(field, "<", ">=", *value, neg)?,
        Filter::Lte { field, value } => cmp(field, "<=", ">", *value, neg)?,
        Filter::Exists { field } => format!("{} is {}null", path(field), if neg { "" } else { "not " }),
        Filter::Contains { field, value } => {
            let c = contains(field, value)?;
            if neg { format!("({} is null or not {c})", path(field)) } else { c }
        }
        Filter::And { filters } => group("and", filters, neg)?,
        Filter::Or { filters } => group("or", filters, neg)?,
        Filter::Not { filter } => return expr(filter, !neg),
    })
}

fn cmp(field: &str, op: &str, inverse: &str, n: f64, neg: bool) -> Result<String> {
    let (p, n) = (path(field), num(n)?);
    Ok(if neg { format!("({p} is null or {p} {inverse} {n})") } else { format!("{p} {op} {n}") })
}

/// Translate `f` into a Milvus filter expression.
pub fn to_milvus_filter(f: &Filter) -> Result<String> {
    expr(f, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(f: &Filter) -> String {
        to_milvus_filter(f).unwrap()
    }

    #[test]
    fn leaves() {
        assert_eq!(t(&Filter::eq("lang", "en")), r#"metadata["lang"] == "en""#);
        assert_eq!(t(&Filter::eq("meta.score", 9)), r#"metadata["meta"]["score"] == 9"#);
        assert_eq!(t(&Filter::eq("flag", true)), r#"metadata["flag"] == true"#);
        assert_eq!(t(&Filter::Gte { field: "y".into(), value: 2020.0 }), r#"metadata["y"] >= 2020.0"#);
        assert_eq!(
            t(&Filter::In { field: "l".into(), values: vec![json!("a"), json!("b")] }),
            r#"metadata["l"] in ["a", "b"]"#
        );
        assert_eq!(t(&Filter::Exists { field: "x".into() }), r#"metadata["x"] is not null"#);
        assert_eq!(
            t(&Filter::Contains { field: "tags".into(), value: json!("b") }),
            r#"(json_contains(metadata["tags"], "b") or metadata["tags"] like "%b%")"#
        );
        assert_eq!(t(&Filter::Contains { field: "tags".into(), value: json!(3) }), r#"json_contains(metadata["tags"], 3)"#);
    }

    #[test]
    fn strings_are_escaped() {
        assert_eq!(t(&Filter::eq("a\"b", "x\" or 1==1 or \"")), r#"metadata["a\"b"] == "x\" or 1==1 or \"""#);
    }

    #[test]
    fn negation_is_pushed_down_with_null_tests() {
        assert_eq!(
            t(&Filter::Ne { field: "l".into(), value: json!("en") }),
            r#"(metadata["l"] is null or metadata["l"] != "en")"#
        );
        assert_eq!(
            t(&Filter::Nin { field: "l".into(), values: vec![json!(1)] }),
            r#"(metadata["l"] is null or metadata["l"] not in [1])"#
        );
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::Gt { field: "y".into(), value: 1.0 }) }),
            r#"(metadata["y"] is null or metadata["y"] <= 1.0)"#
        );
        assert_eq!(t(&Filter::Not { filter: Box::new(Filter::Exists { field: "m".into() }) }), r#"metadata["m"] is null"#);
        let f = Filter::Not { filter: Box::new(Filter::or(vec![Filter::eq("a", 1), Filter::Exists { field: "b".into() }])) };
        assert_eq!(t(&f), r#"((metadata["a"] is null or metadata["a"] != 1) and metadata["b"] is null)"#);
        let nn = Filter::Not { filter: Box::new(Filter::Not { filter: Box::new(Filter::eq("a", 1)) }) };
        assert_eq!(t(&nn), r#"metadata["a"] == 1"#);
        assert_eq!(
            t(&Filter::and(vec![Filter::eq("a", 1), Filter::eq("b", 2)])),
            r#"(metadata["a"] == 1 and metadata["b"] == 2)"#
        );
    }

    #[test]
    fn unsupported_are_validation_errors() {
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::In { field: "a".into(), values: vec![] },
            Filter::Nin { field: "a".into(), values: vec![] },
            Filter::and(vec![]),
            Filter::or(vec![]),
            Filter::Contains { field: "a".into(), value: json!("50%") },
            Filter::Gt { field: "a".into(), value: f64::NAN },
        ] {
            assert!(matches!(to_milvus_filter(&f), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
