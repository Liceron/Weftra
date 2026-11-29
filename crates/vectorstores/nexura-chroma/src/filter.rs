//! Translation of the portable [`Filter`] into Chroma `where` / `where_document` JSON.
//!
//! Chroma metadata is flat (scalars only) and its `where` language has `$eq $ne $gt $gte $lt
//! $lte $in $nin $and $or`; document text filtering is separate (`where_document` with
//! `$contains` / `$not_contains`). There is no `$exists` and no `$not`, and no nested paths.
//!
//! * `Not` is pushed down with De Morgan and operator inversion (`Eq`<->`Ne`, `In`<->`Nin`,
//!   `Gt`<->`Lte`, `Gte`<->`Lt`). For records *lacking* the field this can differ from
//!   [`Filter::matches`] on range operators.
//! * `Contains` is supported only against the document text, via the reserved field
//!   [`DOCUMENT_FIELD`], as a top-level conjunct.
//! * Everything else Chroma cannot express (`Exists`, `Contains` on metadata, dotted/nested
//!   paths, null/array/object operands, an empty `or`) is a clear validation error.

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Map, Value};

/// Pseudo field name: `Filter::Contains { field: DOCUMENT_FIELD, value: "text" }` filters on the
/// stored document text (`where_document`).
pub const DOCUMENT_FIELD: &str = "__document__";

/// Reserved metadata key holding the full JSON metadata of a record.
pub(crate) const META_KEY: &str = "_nexura_meta";

/// A translated filter.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChromaFilter {
    /// Metadata `where` clause.
    pub where_clause: Option<Value>,
    /// Document `where_document` clause.
    pub where_document: Option<Value>,
}

impl ChromaFilter {
    /// Insert the clauses into a request body.
    pub fn apply(&self, body: &mut Value) {
        if let Some(w) = &self.where_clause {
            body["where"] = w.clone();
        }
        if let Some(w) = &self.where_document {
            body["where_document"] = w.clone();
        }
    }
}

fn unsupported(what: impl std::fmt::Display) -> NexuraError {
    NexuraError::validation(format!("Chroma cannot express this filter: {what}"))
}

fn check_field(field: &str) -> Result<()> {
    if field == META_KEY || field.starts_with("_nexura_") {
        return Err(NexuraError::validation(format!("metadata key '{field}' is reserved by nexura-chroma")));
    }
    if field.contains('.') {
        return Err(unsupported(format!("nested metadata path '{field}' (Chroma metadata is flat)")));
    }
    Ok(())
}

fn scalar(field: &str, v: &Value) -> Result<Value> {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Ok(v.clone()),
        other => Err(unsupported(format!(
            "field '{field}' compared with {} (only string, number and boolean values are supported)",
            match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            }
        ))),
    }
}

fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn leaf(field: &str, op: &str, v: Value) -> Value {
    let mut inner = Map::new();
    inner.insert(op.to_string(), v);
    let mut m = Map::new();
    m.insert(field.to_string(), Value::Object(inner));
    Value::Object(m)
}

fn list(field: &str, op: &str, values: &[Value]) -> Result<Value> {
    if values.is_empty() {
        return Err(unsupported(format!("empty value list for {op} on '{field}'")));
    }
    let vs = values.iter().map(|v| scalar(field, v)).collect::<Result<Vec<_>>>()?;
    Ok(leaf(field, op, Value::Array(vs)))
}

fn negate(f: &Filter) -> Result<Filter> {
    Ok(match f.clone() {
        Filter::Eq { field, value } => Filter::Ne { field, value },
        Filter::Ne { field, value } => Filter::Eq { field, value },
        Filter::In { field, values } => Filter::Nin { field, values },
        Filter::Nin { field, values } => Filter::In { field, values },
        Filter::Gt { field, value } => Filter::Lte { field, value },
        Filter::Gte { field, value } => Filter::Lt { field, value },
        Filter::Lt { field, value } => Filter::Gte { field, value },
        Filter::Lte { field, value } => Filter::Gt { field, value },
        Filter::And { filters } => Filter::Or { filters: filters.iter().map(negate).collect::<Result<_>>()? },
        Filter::Or { filters } => Filter::And { filters: filters.iter().map(negate).collect::<Result<_>>()? },
        Filter::Not { filter } => *filter,
        Filter::Exists { field } => return Err(unsupported(format!("'exists' on '{field}' (Chroma has no $exists operator)"))),
        Filter::Contains { field, .. } => return Err(unsupported(format!("negated 'contains' on '{field}' outside the top level"))),
    })
}

/// Metadata-only translation; `None` means "matches everything".
fn to_where(f: &Filter) -> Result<Option<Value>> {
    let w = match f {
        Filter::Eq { field, value } => {
            check_field(field)?;
            leaf(field, "$eq", scalar(field, value)?)
        }
        Filter::Ne { field, value } => {
            check_field(field)?;
            leaf(field, "$ne", scalar(field, value)?)
        }
        Filter::In { field, values } => {
            check_field(field)?;
            list(field, "$in", values)?
        }
        Filter::Nin { field, values } => {
            check_field(field)?;
            list(field, "$nin", values)?
        }
        Filter::Gt { field, value } => {
            check_field(field)?;
            leaf(field, "$gt", number(*value))
        }
        Filter::Gte { field, value } => {
            check_field(field)?;
            leaf(field, "$gte", number(*value))
        }
        Filter::Lt { field, value } => {
            check_field(field)?;
            leaf(field, "$lt", number(*value))
        }
        Filter::Lte { field, value } => {
            check_field(field)?;
            leaf(field, "$lte", number(*value))
        }
        Filter::Exists { field } => return Err(unsupported(format!("'exists' on '{field}' (Chroma has no $exists operator)"))),
        Filter::Contains { field, .. } if field.as_str() == DOCUMENT_FIELD => {
            return Err(unsupported("document 'contains' must be a top-level conjunct, not inside or/not"));
        }
        Filter::Contains { field, .. } => {
            return Err(unsupported(format!("'contains' on metadata field '{field}' (use the document pseudo-field for text search)")));
        }
        Filter::And { filters } => return join("$and", filters),
        Filter::Or { filters } => {
            if filters.is_empty() {
                return Err(unsupported("empty 'or' matches nothing"));
            }
            return join("$or", filters);
        }
        Filter::Not { filter } => {
            let n = negate(filter)?;
            // `Not(And([]))` becomes an empty Or, which `join` reports as unsupported.
            return match &n {
                Filter::Or { filters } if filters.is_empty() => Err(unsupported("negation of an always-true filter")),
                _ => to_where(&n),
            };
        }
    };
    Ok(Some(w))
}

fn join(op: &str, filters: &[Filter]) -> Result<Option<Value>> {
    let mut parts = Vec::new();
    for f in filters {
        if let Some(w) = to_where(f)? {
            parts.push(w);
        }
    }
    Ok(match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(json!({ op: parts })),
    })
}

fn conjuncts<'a>(f: &'a Filter, out: &mut Vec<&'a Filter>) {
    match f {
        Filter::And { filters } => filters.iter().for_each(|x| conjuncts(x, out)),
        other => out.push(other),
    }
}

/// Translate `f` into Chroma `where` / `where_document` clauses.
///
/// Top-level conjuncts that are `Contains { field: DOCUMENT_FIELD, .. }` (or the negation of one)
/// become `where_document`; the rest become `where`.
pub fn to_chroma_filter(f: &Filter) -> Result<ChromaFilter> {
    let mut flat = Vec::new();
    conjuncts(f, &mut flat);
    let mut docs = Vec::new();
    let mut rest: Vec<Filter> = Vec::new();
    for c in flat {
        match c {
            Filter::Contains { field, value } if field.as_str() == DOCUMENT_FIELD => {
                let s = value.as_str().ok_or_else(|| unsupported("document 'contains' needs a string"))?;
                docs.push(json!({"$contains": s}));
            }
            Filter::Not { filter } => match filter.as_ref() {
                Filter::Contains { field, value } if field.as_str() == DOCUMENT_FIELD => {
                    let s = value.as_str().ok_or_else(|| unsupported("document 'contains' needs a string"))?;
                    docs.push(json!({"$not_contains": s}));
                }
                _ => rest.push(c.clone()),
            },
            _ => rest.push(c.clone()),
        }
    }
    let where_clause = join("$and", &rest)?;
    let where_document = match docs.len() {
        0 => None,
        1 => docs.pop(),
        _ => Some(json!({"$and": docs})),
    };
    Ok(ChromaFilter { where_clause, where_document })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(f: &Filter) -> Value {
        to_chroma_filter(f).unwrap().where_clause.unwrap()
    }

    #[test]
    fn comparison_operators() {
        assert_eq!(w(&Filter::eq("lang", "en")), json!({"lang":{"$eq":"en"}}));
        assert_eq!(w(&Filter::eq("n", 3)), json!({"n":{"$eq":3}}));
        assert_eq!(w(&Filter::Ne { field: "lang".into(), value: json!("en") }), json!({"lang":{"$ne":"en"}}));
        assert_eq!(w(&Filter::Gt { field: "y".into(), value: 2020.0 }), json!({"y":{"$gt":2020}}));
        assert_eq!(w(&Filter::Gte { field: "y".into(), value: 2.5 }), json!({"y":{"$gte":2.5}}));
        assert_eq!(w(&Filter::Lt { field: "y".into(), value: 1.0 }), json!({"y":{"$lt":1}}));
        assert_eq!(w(&Filter::Lte { field: "y".into(), value: 1.0 }), json!({"y":{"$lte":1}}));
        assert_eq!(w(&Filter::In { field: "k".into(), values: vec![json!("a"), json!("b")] }), json!({"k":{"$in":["a","b"]}}));
        assert_eq!(w(&Filter::Nin { field: "k".into(), values: vec![json!(1)] }), json!({"k":{"$nin":[1]}}));
    }

    #[test]
    fn boolean_logic_and_negation() {
        let f = Filter::and(vec![Filter::eq("a", "x"), Filter::or(vec![Filter::eq("b", 1), Filter::eq("b", 2)])]);
        assert_eq!(w(&f), json!({"$and":[{"a":{"$eq":"x"}},{"$or":[{"b":{"$eq":1}},{"b":{"$eq":2}}]}]}));
        assert_eq!(w(&Filter::and(vec![Filter::eq("a", "x")])), json!({"a":{"$eq":"x"}}));
        assert_eq!(w(&Filter::Not { filter: Box::new(Filter::eq("a", "x")) }), json!({"a":{"$ne":"x"}}));
        let n = Filter::Not { filter: Box::new(Filter::and(vec![Filter::eq("a", 1), Filter::Gt { field: "b".into(), value: 5.0 }])) };
        assert_eq!(w(&n), json!({"$or":[{"a":{"$ne":1}},{"b":{"$lte":5}}]}));
        let nn = Filter::Not { filter: Box::new(Filter::Not { filter: Box::new(Filter::eq("a", 1)) }) };
        assert_eq!(w(&nn), json!({"a":{"$eq":1}}));
        assert_eq!(to_chroma_filter(&Filter::and(vec![])).unwrap(), ChromaFilter::default());
    }

    #[test]
    fn document_contains_goes_to_where_document() {
        let c = |s: &str| Filter::Contains { field: DOCUMENT_FIELD.into(), value: json!(s) };
        let f = Filter::and(vec![Filter::eq("lang", "en"), c("rust")]);
        let t = to_chroma_filter(&f).unwrap();
        assert_eq!(t.where_clause, Some(json!({"lang":{"$eq":"en"}})));
        assert_eq!(t.where_document, Some(json!({"$contains":"rust"})));
        let both = to_chroma_filter(&Filter::and(vec![c("a"), Filter::Not { filter: Box::new(c("b")) }])).unwrap();
        assert_eq!(both.where_clause, None);
        assert_eq!(both.where_document, Some(json!({"$and":[{"$contains":"a"},{"$not_contains":"b"}]})));
        let mut body = json!({"ids": []});
        t.apply(&mut body);
        assert_eq!(body["where"], json!({"lang":{"$eq":"en"}}));
        assert_eq!(body["where_document"], json!({"$contains":"rust"}));
        // document contains nested under or is not expressible
        assert!(to_chroma_filter(&Filter::or(vec![c("a"), Filter::eq("x", 1)])).is_err());
    }

    #[test]
    fn inexpressible_filters_are_validation_errors() {
        let bad = [
            Filter::Exists { field: "a".into() },
            Filter::eq("a.b", 1),
            Filter::Contains { field: "tags".into(), value: json!("x") },
            Filter::eq("a", json!(null)),
            Filter::eq("a", json!([1])),
            Filter::In { field: "a".into(), values: vec![] },
            Filter::or(vec![]),
            Filter::eq("_nexura_meta", "x"),
            Filter::Not { filter: Box::new(Filter::Exists { field: "a".into() }) },
        ];
        for f in bad {
            let e = to_chroma_filter(&f).unwrap_err();
            assert!(matches!(e, NexuraError::Validation(_)), "{f:?} -> {e:?}");
        }
        let msg = to_chroma_filter(&Filter::eq("a.b", 1)).unwrap_err().to_string();
        assert!(msg.contains("nested") && msg.contains("a.b"), "{msg}");
    }
}
