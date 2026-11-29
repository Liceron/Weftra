//! Translation of the portable [`Filter`] into the Elasticsearch / OpenSearch query DSL
//! (identical for both engines).
//!
//! Query DSL reference: <https://www.elastic.co/docs/reference/query-languages/query-dsl/query-dsl-bool-query>
//! (`bool` with `filter` / `should` / `must_not`), `term`, `terms`, `range`, `exists`, `wildcard`.
//!
//! Metadata lives in the `metadata` object, so field `a.b` is the path `metadata.a.b`. The index
//! mapping (see the client docs) maps every metadata string to `keyword` and every number to
//! `double`, so `term`/`terms`/`range` are exact and `1 == 1.0`.
//!
//! * `Ne`/`Nin`/`Not` use `must_not`, which also matches documents lacking the field, like
//!   [`Filter::matches`].
//! * `Exists` is the `exists` query (false for `null`/missing, like the reference).
//! * `Contains`: a `term` (matches array members, since arrays of keywords match any element) OR,
//!   for string values, a case-sensitive `wildcard` substring match; `*`, `?` and `\` in the value
//!   are escaped.
//! * Empty `in` matches nothing, empty `nin` and empty `and` match everything, empty `or` nothing.
//! * null/array/object operands are rejected with a validation error.

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Value};

fn field_path(field: &str) -> String {
    format!("metadata.{field}")
}

fn scalar(field: &str, v: &Value) -> Result<Value> {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Ok(v.clone()),
        other => Err(NexuraError::validation(format!(
            "Elasticsearch filter: cannot compare '{field}' with {} (only strings, numbers and booleans)",
            match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            }
        ))),
    }
}

fn not(q: Value) -> Value {
    json!({"bool": {"must_not": [q]}})
}

fn wildcard_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

fn convert(f: &Filter) -> Result<Value> {
    Ok(match f {
        Filter::Eq { field, value } => json!({"term": {field_path(field): scalar(field, value)?}}),
        Filter::Ne { field, value } => not(json!({"term": {field_path(field): scalar(field, value)?}})),
        Filter::In { field, values } => {
            if values.is_empty() {
                return Ok(json!({"match_none": {}}));
            }
            let vs = values.iter().map(|v| scalar(field, v)).collect::<Result<Vec<_>>>()?;
            json!({"terms": {field_path(field): vs}})
        }
        Filter::Nin { field, values } => {
            if values.is_empty() {
                return Ok(json!({"match_all": {}}));
            }
            not(convert(&Filter::In { field: field.clone(), values: values.clone() })?)
        }
        Filter::Gt { field, value } => json!({"range": {field_path(field): {"gt": value}}}),
        Filter::Gte { field, value } => json!({"range": {field_path(field): {"gte": value}}}),
        Filter::Lt { field, value } => json!({"range": {field_path(field): {"lt": value}}}),
        Filter::Lte { field, value } => json!({"range": {field_path(field): {"lte": value}}}),
        Filter::Exists { field } => json!({"exists": {"field": field_path(field)}}),
        Filter::Contains { field, value } => {
            let term = json!({"term": {field_path(field): scalar(field, value)?}});
            match value {
                Value::String(s) => json!({"bool": {"should": [
                    term,
                    {"wildcard": {field_path(field): {"value": format!("*{}*", wildcard_escape(s))}}}
                ], "minimum_should_match": 1}}),
                _ => term,
            }
        }
        Filter::And { filters } => {
            if filters.is_empty() {
                return Ok(json!({"match_all": {}}));
            }
            json!({"bool": {"filter": filters.iter().map(convert).collect::<Result<Vec<_>>>()?}})
        }
        Filter::Or { filters } => {
            if filters.is_empty() {
                return Ok(json!({"match_none": {}}));
            }
            json!({"bool": {"should": filters.iter().map(convert).collect::<Result<Vec<_>>>()?, "minimum_should_match": 1}})
        }
        Filter::Not { filter } => not(convert(filter)?),
    })
}

/// Translate `f` into a query-DSL clause usable as `knn.filter` or inside a `bool.filter`.
pub fn to_elastic_filter(f: &Filter) -> Result<Value> {
    convert(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(f: &Filter) -> Value {
        to_elastic_filter(f).unwrap()
    }

    #[test]
    fn leaves() {
        assert_eq!(t(&Filter::eq("lang", "en")), json!({"term": {"metadata.lang": "en"}}));
        assert_eq!(t(&Filter::eq("meta.score", 9)), json!({"term": {"metadata.meta.score": 9}}));
        assert_eq!(t(&Filter::eq("flag", true)), json!({"term": {"metadata.flag": true}}));
        assert_eq!(t(&Filter::Gt { field: "y".into(), value: 2020.0 }), json!({"range": {"metadata.y": {"gt": 2020.0}}}));
        assert_eq!(t(&Filter::Lte { field: "y".into(), value: 1.0 }), json!({"range": {"metadata.y": {"lte": 1.0}}}));
        assert_eq!(t(&Filter::Exists { field: "x".into() }), json!({"exists": {"field": "metadata.x"}}));
        assert_eq!(
            t(&Filter::In { field: "l".into(), values: vec![json!("a"), json!("b")] }),
            json!({"terms": {"metadata.l": ["a", "b"]}})
        );
        assert_eq!(t(&Filter::Contains { field: "tags".into(), value: json!(3) }), json!({"term": {"metadata.tags": 3}}));
        assert_eq!(
            t(&Filter::Contains { field: "title".into(), value: json!("a*b") }),
            json!({"bool": {"should": [{"term": {"metadata.title": "a*b"}}, {"wildcard": {"metadata.title": {"value": "*a\\*b*"}}}], "minimum_should_match": 1}})
        );
    }

    #[test]
    fn negation_and_logic() {
        assert_eq!(
            t(&Filter::Ne { field: "l".into(), value: json!("en") }),
            json!({"bool": {"must_not": [{"term": {"metadata.l": "en"}}]}})
        );
        assert_eq!(
            t(&Filter::Nin { field: "l".into(), values: vec![json!(1)] }),
            json!({"bool": {"must_not": [{"terms": {"metadata.l": [1]}}]}})
        );
        let f = Filter::and(vec![Filter::eq("a", 1), Filter::Not { filter: Box::new(Filter::or(vec![Filter::eq("b", 2), Filter::eq("c", 3)])) }]);
        assert_eq!(
            t(&f),
            json!({"bool": {"filter": [
                {"term": {"metadata.a": 1}},
                {"bool": {"must_not": [{"bool": {"should": [{"term": {"metadata.b": 2}}, {"term": {"metadata.c": 3}}], "minimum_should_match": 1}}]}}
            ]}})
        );
        assert_eq!(t(&Filter::and(vec![])), json!({"match_all": {}}));
        assert_eq!(t(&Filter::or(vec![])), json!({"match_none": {}}));
        assert_eq!(t(&Filter::In { field: "a".into(), values: vec![] }), json!({"match_none": {}}));
        assert_eq!(t(&Filter::Nin { field: "a".into(), values: vec![] }), json!({"match_all": {}}));
    }

    #[test]
    fn unsupported_are_validation_errors() {
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::In { field: "a".into(), values: vec![json!({})] },
            Filter::Contains { field: "a".into(), value: json!([1]) },
        ] {
            assert!(matches!(to_elastic_filter(&f), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
