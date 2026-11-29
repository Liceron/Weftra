//! Translation of the portable [`Filter`] into a RediSearch (DIALECT 2) query expression used as
//! the KNN pre-filter (`(<expr>)=>[KNN ...]`) or the count query.
//!
//! Syntax: tag `@f:{v}` with escaped values, numeric ranges `@f:[min max]` / `[(x +inf]`,
//! intersection by juxtaposition, union `|`, negation `-`
//! (<https://redis.io/docs/latest/develop/ai/search-and-query/query/>).
//!
//! Metadata is mirrored into typed attributes at write time (see [`crate::commands::FieldKind`]):
//! a metadata path `a.b` has separate string / bool / number / array-element / exists attributes,
//! so `Eq("year", "2020")` and `Eq("year", 2020)` never collide. Nested objects are flattened to
//! dotted paths, so nested filters work. Attributes that do not exist in the index yet (no
//! record ever carried that key/type) cannot be referenced in a query (RediSearch rejects unknown
//! fields), so such a leaf is folded to constant false (true under negation) before the
//! expression is built, with full constant folding through `and`/`or`/`not`.
//!
//! Limits (validation errors): `null`, array and object operands; empty-string `Eq`/`In` values
//! (empty TAG values are not indexable); `Contains` with a value that is not a non-empty
//! string, bool or number. `Contains` on arrays is element membership; **substring matching on
//! string fields is not supported** (it is exact equality on the stored string).

use std::collections::BTreeSet;

use nexura_core::{Filter, NexuraError, Result};
use serde_json::Value;

use crate::commands::{array_element_tag, escape_tag, field_name, FieldKind};

/// Result of translating a filter.
#[derive(Debug, Clone, PartialEq)]
pub enum Query {
    /// Matches every document (`*`).
    MatchAll,
    /// Matches nothing: the caller must not query the server.
    MatchNone,
    /// A RediSearch expression.
    Expr(String),
}

impl Query {
    /// The expression to send, or `None` for [`Query::MatchNone`].
    pub fn expr(&self) -> Option<String> {
        match self {
            Query::MatchAll => Some("*".into()),
            Query::MatchNone => None,
            Query::Expr(e) => Some(e.clone()),
        }
    }
}

/// Translate `filter`; `known` holds the attribute names that exist in the collection's index.
pub fn to_redis_query(filter: &Filter, known: &BTreeSet<String>) -> Result<Query> {
    translate(filter, known)
}

fn check_field(field: &str) -> Result<()> {
    if field.is_empty() || field.split('.').any(str::is_empty) {
        return Err(NexuraError::validation(format!("Redis filter: invalid field name '{field}'")));
    }
    Ok(())
}

fn num(n: f64) -> Result<String> {
    if n.is_finite() { Ok(format!("{n}")) } else { Err(NexuraError::validation("Redis filter: non-finite number")) }
}

fn leaf(known: &BTreeSet<String>, name: String, expr: String) -> Query {
    if known.contains(&name) { Query::Expr(expr) } else { Query::MatchNone }
}

fn eq(field: &str, value: &Value, known: &BTreeSet<String>) -> Result<Query> {
    check_field(field)?;
    Ok(match value {
        Value::String(s) if !s.is_empty() => {
            let n = field_name(field, FieldKind::Str);
            let e = format!("@{n}:{{{}}}", escape_tag(s));
            leaf(known, n, e)
        }
        Value::Bool(b) => {
            let n = field_name(field, FieldKind::Bool);
            let e = format!("@{n}:{{{b}}}");
            leaf(known, n, e)
        }
        Value::Number(x) => {
            let f = num(x.as_f64().unwrap_or(f64::NAN))?;
            let n = field_name(field, FieldKind::Num);
            let e = format!("@{n}:[{f} {f}]");
            leaf(known, n, e)
        }
        other => {
            return Err(NexuraError::validation(format!(
                "Redis filter: cannot compare '{field}' with {} (only non-empty strings, numbers and booleans)",
                match other {
                    Value::Null => "null",
                    Value::String(_) => "an empty string",
                    Value::Array(_) => "an array",
                    _ => "an object",
                }
            )))
        }
    })
}

fn range(field: &str, range: String, known: &BTreeSet<String>) -> Result<Query> {
    check_field(field)?;
    let n = field_name(field, FieldKind::Num);
    let e = format!("@{n}:{range}");
    Ok(leaf(known, n, e))
}

fn or(parts: Vec<Query>) -> Query {
    let mut exprs = Vec::new();
    for p in parts {
        match p {
            Query::MatchAll => return Query::MatchAll,
            Query::MatchNone => {}
            Query::Expr(e) => exprs.push(e),
        }
    }
    match exprs.len() {
        0 => Query::MatchNone,
        1 => Query::Expr(exprs.remove(0)),
        _ => Query::Expr(format!("({})", exprs.join(" | "))),
    }
}

fn and(parts: Vec<Query>) -> Query {
    let mut exprs = Vec::new();
    for p in parts {
        match p {
            Query::MatchNone => return Query::MatchNone,
            Query::MatchAll => {}
            Query::Expr(e) => exprs.push(e),
        }
    }
    match exprs.len() {
        0 => Query::MatchAll,
        1 => Query::Expr(exprs.remove(0)),
        _ => Query::Expr(format!("({})", exprs.join(" "))),
    }
}

fn not(q: Query) -> Query {
    match q {
        Query::MatchAll => Query::MatchNone,
        Query::MatchNone => Query::MatchAll,
        Query::Expr(e) => Query::Expr(format!("-{}", if e.starts_with('(') { e } else { format!("({e})") })),
    }
}

fn translate(f: &Filter, known: &BTreeSet<String>) -> Result<Query> {
    Ok(match f {
        Filter::Eq { field, value } => eq(field, value, known)?,
        Filter::Ne { field, value } => not(eq(field, value, known)?),
        Filter::In { field, values } => or(values.iter().map(|v| eq(field, v, known)).collect::<Result<Vec<_>>>()?),
        Filter::Nin { field, values } => not(or(values.iter().map(|v| eq(field, v, known)).collect::<Result<Vec<_>>>()?)),
        Filter::Gt { field, value } => range(field, format!("[({} +inf]", num(*value)?), known)?,
        Filter::Gte { field, value } => range(field, format!("[{} +inf]", num(*value)?), known)?,
        Filter::Lt { field, value } => range(field, format!("[-inf ({}]", num(*value)?), known)?,
        Filter::Lte { field, value } => range(field, format!("[-inf {}]", num(*value)?), known)?,
        Filter::Exists { field } => {
            check_field(field)?;
            let n = field_name(field, FieldKind::Exists);
            leaf(known, n.clone(), format!("@{n}:{{1}}"))
        }
        Filter::Contains { field, value } => {
            check_field(field)?;
            let tag = array_element_tag(value).ok_or_else(|| NexuraError::validation("Redis filter: 'contains' needs a non-empty string, number or boolean"))?;
            let n = field_name(field, FieldKind::Array);
            let e = format!("@{n}:{{{}}}", escape_tag(&tag));
            leaf(known, n, e)
        }
        Filter::And { filters } => and(filters.iter().map(|x| translate(x, known)).collect::<Result<Vec<_>>>()?),
        Filter::Or { filters } => or(filters.iter().map(|x| translate(x, known)).collect::<Result<Vec<_>>>()?),
        Filter::Not { filter } => not(translate(filter, known)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all_known(fields: &[(&str, FieldKind)]) -> BTreeSet<String> {
        fields.iter().map(|(p, k)| field_name(p, *k)).collect()
    }
    fn q(f: &Filter, known: &BTreeSet<String>) -> Query {
        to_redis_query(f, known).unwrap()
    }
    fn expr(f: &Filter, known: &BTreeSet<String>) -> String {
        match q(f, known) {
            Query::Expr(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn eq_by_type_with_escaping_and_nesting() {
        let k = all_known(&[("lang", FieldKind::Str), ("flag", FieldKind::Bool), ("year", FieldKind::Num), ("meta.score", FieldKind::Num)]);
        assert_eq!(expr(&Filter::eq("lang", "en US"), &k), format!("@{}:{{en\\ US}}", field_name("lang", FieldKind::Str)));
        assert_eq!(expr(&Filter::eq("flag", true), &k), format!("@{}:{{true}}", field_name("flag", FieldKind::Bool)));
        assert_eq!(expr(&Filter::eq("year", 2021), &k), format!("@{n}:[2021 2021]", n = field_name("year", FieldKind::Num)));
        assert_eq!(expr(&Filter::eq("meta.score", 9.5), &k), format!("@{n}:[9.5 9.5]", n = field_name("meta.score", FieldKind::Num)));
        // injection attempt stays inside an escaped tag
        let e = expr(&Filter::eq("lang", "x}|@evil:{y"), &all_known(&[("lang", FieldKind::Str)]));
        assert!(e.contains("x\\}\\|\\@evil\\:\\{y"), "{e}");
    }

    #[test]
    fn unknown_attribute_folds_to_constants() {
        let none = BTreeSet::new();
        assert_eq!(q(&Filter::eq("lang", "en"), &none), Query::MatchNone);
        assert_eq!(q(&Filter::Ne { field: "lang".into(), value: json!("en") }, &none), Query::MatchAll);
        assert_eq!(q(&Filter::Nin { field: "x".into(), values: vec![json!(1)] }, &none), Query::MatchAll);
        assert_eq!(q(&Filter::Exists { field: "x".into() }, &none), Query::MatchNone);
        assert_eq!(q(&Filter::Not { filter: Box::new(Filter::Exists { field: "meta".into() }) }, &none), Query::MatchAll);
        let k = all_known(&[("a", FieldKind::Str)]);
        let f = Filter::and(vec![Filter::eq("a", "x"), Filter::eq("zzz", "y")]);
        assert_eq!(q(&f, &k), Query::MatchNone);
        let f = Filter::or(vec![Filter::eq("a", "x"), Filter::eq("zzz", "y")]);
        assert_eq!(expr(&f, &k), format!("@{}:{{x}}", field_name("a", FieldKind::Str)));
        assert_eq!(Query::MatchAll.expr().as_deref(), Some("*"));
        assert_eq!(Query::MatchNone.expr(), None);
    }

    #[test]
    fn ne_in_nin() {
        let k = all_known(&[("lang", FieldKind::Str), ("y", FieldKind::Num)]);
        let s = field_name("lang", FieldKind::Str);
        let n = field_name("y", FieldKind::Num);
        assert_eq!(expr(&Filter::Ne { field: "lang".into(), value: json!("en") }, &k), format!("-(@{s}:{{en}})"));
        assert_eq!(
            expr(&Filter::In { field: "lang".into(), values: vec![json!("fr"), json!("de"), json!(3)] }, &k),
            format!("(@{s}:{{fr}} | @{s}:{{de}})")
        );
        assert_eq!(
            expr(&Filter::In { field: "y".into(), values: vec![json!(2020), json!(2022)] }, &k),
            format!("(@{n}:[2020 2020] | @{n}:[2022 2022])")
        );
        assert_eq!(expr(&Filter::Nin { field: "lang".into(), values: vec![json!("en"), json!("fr")] }, &k), format!("-(@{s}:{{en}} | @{s}:{{fr}})"));
        assert_eq!(q(&Filter::In { field: "lang".into(), values: vec![] }, &k), Query::MatchNone);
        assert_eq!(q(&Filter::Nin { field: "lang".into(), values: vec![] }, &k), Query::MatchAll);
    }

    #[test]
    fn numeric_ranges() {
        let k = all_known(&[("year", FieldKind::Num)]);
        let n = field_name("year", FieldKind::Num);
        assert_eq!(expr(&Filter::Gt { field: "year".into(), value: 2020.0 }, &k), format!("@{n}:[(2020 +inf]"));
        assert_eq!(expr(&Filter::Gte { field: "year".into(), value: 2020.0 }, &k), format!("@{n}:[2020 +inf]"));
        assert_eq!(expr(&Filter::Lt { field: "year".into(), value: 2020.5 }, &k), format!("@{n}:[-inf (2020.5]"));
        assert_eq!(expr(&Filter::Lte { field: "year".into(), value: -1.0 }, &k), format!("@{n}:[-inf -1]"));
        assert_eq!(q(&Filter::Gt { field: "other".into(), value: 1.0 }, &k), Query::MatchNone);
    }

    #[test]
    fn exists_and_contains() {
        let k = all_known(&[("tags", FieldKind::Exists), ("tags", FieldKind::Array)]);
        assert_eq!(expr(&Filter::Exists { field: "tags".into() }, &k), format!("@{}:{{1}}", field_name("tags", FieldKind::Exists)));
        let a = field_name("tags", FieldKind::Array);
        assert_eq!(expr(&Filter::Contains { field: "tags".into(), value: json!("b") }, &k), format!("@{a}:{{s\\:b}}"));
        assert_eq!(expr(&Filter::Contains { field: "tags".into(), value: json!(5) }, &k), format!("@{a}:{{n\\:5}}"));
        assert_eq!(expr(&Filter::Contains { field: "tags".into(), value: json!(true) }, &k), format!("@{a}:{{b\\:true}}"));
        assert!(matches!(to_redis_query(&Filter::Contains { field: "tags".into(), value: json!(null) }, &k), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn boolean_combinators() {
        let k = all_known(&[("a", FieldKind::Str), ("b", FieldKind::Num), ("c", FieldKind::Bool)]);
        let (a, b, c) = (field_name("a", FieldKind::Str), field_name("b", FieldKind::Num), field_name("c", FieldKind::Bool));
        let f = Filter::and(vec![
            Filter::or(vec![Filter::eq("a", "x"), Filter::eq("b", 2)]),
            Filter::Not { filter: Box::new(Filter::eq("c", true)) },
        ]);
        assert_eq!(expr(&f, &k), format!("((@{a}:{{x}} | @{b}:[2 2]) -(@{c}:{{true}}))"));
        // double negation: -( -(x) ) keeps valid grouping
        let nn = Filter::Not { filter: Box::new(Filter::Not { filter: Box::new(Filter::eq("a", "x")) }) };
        assert_eq!(expr(&nn, &k), format!("-(-(@{a}:{{x}}))"));
        assert_eq!(q(&Filter::and(vec![]), &k), Query::MatchAll);
        assert_eq!(q(&Filter::or(vec![]), &k), Query::MatchNone);
        assert_eq!(expr(&Filter::and(vec![Filter::eq("a", "x")]), &k), format!("@{a}:{{x}}"));
    }

    #[test]
    fn validation_errors() {
        let k = BTreeSet::new();
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::eq("a", json!({"x": 1})),
            Filter::eq("a", ""),
            Filter::eq("", 1),
            Filter::eq("a..b", 1),
            Filter::Gt { field: "a".into(), value: f64::NAN },
            Filter::Lte { field: "a".into(), value: f64::INFINITY },
            Filter::Exists { field: ".a".into() },
        ] {
            assert!(matches!(to_redis_query(&f, &k), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
