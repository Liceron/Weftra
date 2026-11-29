//! Metadata property naming and translation of the portable [`Filter`] into Weaviate GraphQL
//! `where` filters.
//!
//! Reference: <https://docs.weaviate.io/weaviate/api/graphql/filters> (operators `And Or Not Equal
//! NotEqual GreaterThan GreaterThanEqual LessThan LessThanEqual ContainsAny ContainsNone IsNull`,
//! values `valueText valueNumber valueBoolean`, nested conditions in `operands`).
//!
//! # Property layout
//! Weaviate is schema-typed, so every scalar metadata leaf becomes a typed property named
//! `m_<hex(path)>_<kind>` with kind `s` (text, `field` tokenization), `n` (number), `b` (boolean),
//! `sa` (text array) or `na` (number array); the same path holding a string in one record and a
//! number in another simply uses two properties. Properties are created on demand by the store.
//! Arrays of other types, empty arrays and nulls are not filterable.
//!
//! # Semantics
//! * A `where` clause may only name properties that exist in the schema, so translation takes the
//!   set of known property names and resolves conditions on missing properties to
//!   constant true/false ([`Where::True`] / [`Where::False`]); the store short-circuits those.
//! * `Not` is pushed to the leaves (De Morgan) and written as "complement OR is-null", so records
//!   lacking the field match negations exactly like [`Filter::matches`]. The class is created with
//!   `invertedIndexConfig.indexNullState = true`, which `IsNull` requires.
//! * `Exists` is "any typed property at the path (or below it, for objects) is not null".
//! * `Contains` matches array membership (`ContainsAny` on the array property) or *equality* on a
//!   string property. Weaviate's `Like` cannot be negated without the underspecified `Not`
//!   operator, so substring matching is not offered.
//! * Rejected with a validation error: null/array/object operands, boolean `contains`.

use std::collections::HashSet;

use nexura_core::{Filter, NexuraError, Result};
use serde_json::{json, Map, Value};

/// The type of a metadata leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Number,
    Bool,
    TextArr,
    NumArr,
}

impl Kind {
    pub(crate) const ALL: [Kind; 5] = [Kind::Text, Kind::Number, Kind::Bool, Kind::TextArr, Kind::NumArr];

    fn suffix(self) -> &'static str {
        match self {
            Kind::Text => "s",
            Kind::Number => "n",
            Kind::Bool => "b",
            Kind::TextArr => "sa",
            Kind::NumArr => "na",
        }
    }

    /// Weaviate `dataType` of the property.
    pub(crate) fn data_type(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Number => "number",
            Kind::Bool => "boolean",
            Kind::TextArr => "text[]",
            Kind::NumArr => "number[]",
        }
    }

    /// Property definition for `POST /v1/schema/{class}/properties`.
    pub(crate) fn property(self, name: &str) -> Value {
        let mut p = json!({"name": name, "dataType": [self.data_type()], "indexFilterable": true});
        if matches!(self, Kind::Text | Kind::TextArr) {
            p["tokenization"] = json!("field");
            p["indexSearchable"] = json!(false);
        }
        p
    }
}

/// Property name for the metadata `path` holding a value of `kind`.
pub(crate) fn prop_name(path: &str, kind: Kind) -> String {
    let hex: String = path.bytes().map(|b| format!("{b:02x}")).collect();
    format!("m_{hex}_{}", kind.suffix())
}

/// Inverse of [`prop_name`].
pub(crate) fn decode_prop(name: &str) -> Option<(String, Kind)> {
    let rest = name.strip_prefix("m_")?;
    let (hex, suffix) = rest.rsplit_once('_')?;
    let kind = Kind::ALL.into_iter().find(|k| k.suffix() == suffix)?;
    if hex.len() % 2 != 0 {
        return None;
    }
    let bytes = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
    Some((String::from_utf8(bytes).ok()?, kind))
}

/// Flatten metadata into typed leaves `(path, kind, value)`.
pub(crate) fn flatten_metadata(meta: &Map<String, Value>) -> Vec<(String, Kind, Value)> {
    fn walk(prefix: &str, v: &Value, out: &mut Vec<(String, Kind, Value)>) {
        let kind = match v {
            Value::String(_) => Some(Kind::Text),
            Value::Number(_) => Some(Kind::Number),
            Value::Bool(_) => Some(Kind::Bool),
            Value::Array(a) if !a.is_empty() && a.iter().all(Value::is_string) => Some(Kind::TextArr),
            Value::Array(a) if !a.is_empty() && a.iter().all(Value::is_number) => Some(Kind::NumArr),
            Value::Object(m) => {
                for (k, x) in m {
                    walk(&format!("{prefix}.{k}"), x, out);
                }
                None
            }
            _ => None,
        };
        if let Some(k) = kind {
            out.push((prefix.trim_start_matches('.').to_string(), k, v.clone()));
        }
    }
    let mut out = Vec::new();
    for (k, v) in meta {
        walk(&format!(".{k}"), v, &mut out);
    }
    out
}

/// A translated filter.
#[derive(Debug, Clone, PartialEq)]
pub enum Where {
    /// Matches every record (no `where` clause needed).
    True,
    /// Matches no record.
    False,
    /// A `where` object (JSON form; use [`render_where`] for GraphQL text).
    Expr(Value),
}

fn cond(prop: &str, op: &str, key: &str, v: Value) -> Where {
    Where::Expr(json!({"path": [prop], "operator": op, key: v}))
}

fn is_null(prop: &str, null: bool) -> Where {
    cond(prop, "IsNull", "valueBoolean", Value::Bool(null))
}

fn join(op: &str, parts: Vec<Where>) -> Where {
    let (identity, absorbing) = if op == "And" { (Where::True, Where::False) } else { (Where::False, Where::True) };
    let mut exprs = Vec::new();
    for p in parts {
        if p == absorbing {
            return absorbing;
        }
        if let Where::Expr(e) = p {
            exprs.push(e);
        }
    }
    match exprs.len() {
        0 => identity,
        1 => Where::Expr(exprs.pop().expect("one")),
        _ => Where::Expr(json!({"operator": op, "operands": exprs})),
    }
}

struct Ctx<'a> {
    known: &'a HashSet<String>,
}

impl Ctx<'_> {
    fn has(&self, prop: &str) -> bool {
        self.known.contains(prop)
    }

    fn eq(&self, field: &str, value: &Value, neg: bool) -> Result<Where> {
        let (kind, key) = match value {
            Value::String(_) => (Kind::Text, "valueText"),
            Value::Number(_) => (Kind::Number, "valueNumber"),
            Value::Bool(_) => (Kind::Bool, "valueBoolean"),
            other => {
                return Err(NexuraError::validation(format!(
                    "Weaviate filter: cannot compare '{field}' with {} (only strings, numbers and booleans)",
                    match other {
                        Value::Null => "null",
                        Value::Array(_) => "an array",
                        _ => "an object",
                    }
                )))
            }
        };
        let prop = prop_name(field, kind);
        Ok(match (self.has(&prop), neg) {
            (false, false) => Where::False,
            (false, true) => Where::True,
            (true, false) => cond(&prop, "Equal", key, value.clone()),
            (true, true) => join("Or", vec![cond(&prop, "NotEqual", key, value.clone()), is_null(&prop, true)]),
        })
    }

    fn range(&self, field: &str, op: &str, inverse: &str, n: f64, neg: bool) -> Result<Where> {
        let num = serde_json::Number::from_f64(n).ok_or_else(|| NexuraError::validation("Weaviate filter: non-finite number"))?;
        let prop = prop_name(field, Kind::Number);
        Ok(match (self.has(&prop), neg) {
            (false, false) => Where::False,
            (false, true) => Where::True,
            (true, false) => cond(&prop, op, "valueNumber", Value::Number(num)),
            (true, true) => join("Or", vec![cond(&prop, inverse, "valueNumber", Value::Number(num)), is_null(&prop, true)]),
        })
    }

    fn exists(&self, field: &str, neg: bool) -> Where {
        let below = format!("{field}.");
        let mut props: Vec<&String> = self
            .known
            .iter()
            .filter(|p| decode_prop(p).is_some_and(|(path, _)| path == field || path.starts_with(&below)))
            .collect();
        props.sort();
        let parts = props.into_iter().map(|p| is_null(p, neg)).collect();
        if neg { join("And", parts) } else { join("Or", parts) }
    }

    fn contains(&self, field: &str, value: &Value, neg: bool) -> Result<Where> {
        // (array property, array value key, scalar property + key for equality)
        let (arr, arr_key, scalar): (Kind, &str, Option<(Kind, &str)>) = match value {
            Value::String(_) => (Kind::TextArr, "valueText", Some((Kind::Text, "valueText"))),
            Value::Number(_) => (Kind::NumArr, "valueNumber", None),
            _ => return Err(NexuraError::validation(format!("Weaviate filter: 'contains' on '{field}' supports strings and numbers only"))),
        };
        let mut parts = Vec::new();
        let ap = prop_name(field, arr);
        if self.has(&ap) {
            parts.push(if neg {
                join("Or", vec![cond(&ap, "ContainsNone", arr_key, json!([value])), is_null(&ap, true)])
            } else {
                cond(&ap, "ContainsAny", arr_key, json!([value]))
            });
        } else {
            parts.push(if neg { Where::True } else { Where::False });
        }
        if let Some((sk, key)) = scalar {
            parts.push(self.eq_kind(field, sk, key, value, neg));
        }
        Ok(if neg { join("And", parts) } else { join("Or", parts) })
    }

    fn eq_kind(&self, field: &str, kind: Kind, key: &str, value: &Value, neg: bool) -> Where {
        let prop = prop_name(field, kind);
        match (self.has(&prop), neg) {
            (false, false) => Where::False,
            (false, true) => Where::True,
            (true, false) => cond(&prop, "Equal", key, value.clone()),
            (true, true) => join("Or", vec![cond(&prop, "NotEqual", key, value.clone()), is_null(&prop, true)]),
        }
    }

    fn expr(&self, f: &Filter, neg: bool) -> Result<Where> {
        Ok(match f {
            Filter::Eq { field, value } => self.eq(field, value, neg)?,
            Filter::Ne { field, value } => self.eq(field, value, !neg)?,
            Filter::In { field, values } => self.in_list(field, values, neg)?,
            Filter::Nin { field, values } => self.in_list(field, values, !neg)?,
            Filter::Gt { field, value } => self.range(field, "GreaterThan", "LessThanEqual", *value, neg)?,
            Filter::Gte { field, value } => self.range(field, "GreaterThanEqual", "LessThan", *value, neg)?,
            Filter::Lt { field, value } => self.range(field, "LessThan", "GreaterThanEqual", *value, neg)?,
            Filter::Lte { field, value } => self.range(field, "LessThanEqual", "GreaterThan", *value, neg)?,
            Filter::Exists { field } => self.exists(field, neg),
            Filter::Contains { field, value } => self.contains(field, value, neg)?,
            Filter::And { filters } => {
                let parts = filters.iter().map(|x| self.expr(x, neg)).collect::<Result<Vec<_>>>()?;
                join(if neg { "Or" } else { "And" }, parts)
            }
            Filter::Or { filters } => {
                let parts = filters.iter().map(|x| self.expr(x, neg)).collect::<Result<Vec<_>>>()?;
                join(if neg { "And" } else { "Or" }, parts)
            }
            Filter::Not { filter } => self.expr(filter, !neg)?,
        })
    }

    fn in_list(&self, field: &str, values: &[Value], neg: bool) -> Result<Where> {
        let parts = values.iter().map(|v| self.eq(field, v, neg)).collect::<Result<Vec<_>>>()?;
        Ok(join(if neg { "And" } else { "Or" }, parts))
    }
}

/// Translate `f` given the names of the properties that exist in the class schema.
pub fn to_weaviate_where(f: &Filter, known_properties: &HashSet<String>) -> Result<Where> {
    Ctx { known: known_properties }.expr(f, false)
}

/// Render a `where` object as GraphQL input text. `operator` values become bare enum
/// identifiers; every other string is a JSON (GraphQL-compatible) string literal, so values can
/// never alter the query structure.
pub fn render_where(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, x)| match (k.as_str(), x) {
                    ("operator", Value::String(s)) if s.chars().all(|c| c.is_ascii_alphabetic()) => format!("{k}:{s}"),
                    _ => format!("{k}:{}", render_where(x)),
                })
                .collect();
            format!("{{{}}}", items.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(render_where).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(paths: &[(&str, Kind)]) -> HashSet<String> {
        paths.iter().map(|(p, k)| prop_name(p, *k)).collect()
    }

    fn expr(f: &Filter, k: &HashSet<String>) -> Value {
        match to_weaviate_where(f, k).unwrap() {
            Where::Expr(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn property_names_round_trip() {
        assert_eq!(prop_name("lang", Kind::Text), "m_6c616e67_s");
        assert_eq!(decode_prop("m_6c616e67_s"), Some(("lang".into(), Kind::Text)));
        assert_eq!(decode_prop(&prop_name("a.b ü", Kind::NumArr)), Some(("a.b ü".into(), Kind::NumArr)));
        assert_eq!(decode_prop("nx_id"), None);
        assert_eq!(decode_prop("m_zz_s"), None);
    }

    #[test]
    fn flatten_assigns_kinds() {
        let m = json!({"lang": "en", "n": {"score": 5, "ok": true}, "tags": ["a"], "nums": [1, 2.5], "mixed": [1, "a"], "e": [], "z": null});
        let mut got: Vec<(String, Kind)> = flatten_metadata(m.as_object().unwrap()).into_iter().map(|(p, k, _)| (p, k)).collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            got,
            vec![
                ("lang".to_string(), Kind::Text),
                ("n.ok".to_string(), Kind::Bool),
                ("n.score".to_string(), Kind::Number),
                ("nums".to_string(), Kind::NumArr),
                ("tags".to_string(), Kind::TextArr)
            ]
        );
    }

    #[test]
    fn leaves_use_typed_properties() {
        let k = known(&[("lang", Kind::Text), ("year", Kind::Number), ("flag", Kind::Bool), ("tags", Kind::TextArr)]);
        assert_eq!(
            expr(&Filter::eq("lang", "en"), &k),
            json!({"path": ["m_6c616e67_s"], "operator": "Equal", "valueText": "en"})
        );
        assert_eq!(expr(&Filter::eq("flag", true), &k)["valueBoolean"], true);
        assert_eq!(expr(&Filter::eq("year", 2021), &k)["valueNumber"], 2021);
        assert_eq!(expr(&Filter::Gte { field: "year".into(), value: 2020.0 }, &k)["operator"], "GreaterThanEqual");
        let inn = expr(&Filter::In { field: "lang".into(), values: vec![json!("a"), json!("b")] }, &k);
        assert_eq!(inn["operator"], "Or");
        assert_eq!(inn["operands"].as_array().unwrap().len(), 2);
        let c = expr(&Filter::Contains { field: "tags".into(), value: json!("b") }, &k);
        assert_eq!(c["operator"], "ContainsAny");
        assert_eq!(c["valueText"], json!(["b"]));
    }

    #[test]
    fn missing_properties_resolve_to_constants() {
        let none = HashSet::new();
        assert_eq!(to_weaviate_where(&Filter::eq("x", "y"), &none).unwrap(), Where::False);
        assert_eq!(to_weaviate_where(&Filter::Ne { field: "x".into(), value: json!("y") }, &none).unwrap(), Where::True);
        assert_eq!(to_weaviate_where(&Filter::Exists { field: "x".into() }, &none).unwrap(), Where::False);
        assert_eq!(to_weaviate_where(&Filter::Not { filter: Box::new(Filter::Exists { field: "x".into() }) }, &none).unwrap(), Where::True);
        assert_eq!(to_weaviate_where(&Filter::and(vec![Filter::eq("x", 1), Filter::eq("y", 2)]), &none).unwrap(), Where::False);
        assert_eq!(to_weaviate_where(&Filter::or(vec![]), &none).unwrap(), Where::False);
        assert_eq!(to_weaviate_where(&Filter::and(vec![]), &none).unwrap(), Where::True);
        // a false branch is dropped from an Or, a true branch absorbs it
        let k = known(&[("a", Kind::Number)]);
        let f = Filter::or(vec![Filter::eq("a", 1), Filter::eq("zzz", 2)]);
        assert_eq!(expr(&f, &k)["operator"], "Equal");
    }

    #[test]
    fn negation_adds_null_tests() {
        let k = known(&[("lang", Kind::Text), ("year", Kind::Number)]);
        let ne = expr(&Filter::Ne { field: "lang".into(), value: json!("en") }, &k);
        assert_eq!(
            ne,
            json!({"operator": "Or", "operands": [
                {"path": ["m_6c616e67_s"], "operator": "NotEqual", "valueText": "en"},
                {"path": ["m_6c616e67_s"], "operator": "IsNull", "valueBoolean": true}]})
        );
        let n = expr(&Filter::Not { filter: Box::new(Filter::Gt { field: "year".into(), value: 1.0 }) }, &k);
        assert_eq!(n["operands"][0]["operator"], "LessThanEqual");
        assert_eq!(n["operands"][1]["valueBoolean"], true);
        let nex = expr(&Filter::Not { filter: Box::new(Filter::Exists { field: "year".into() }) }, &k);
        assert_eq!(nex["operator"], "IsNull");
        assert_eq!(nex["valueBoolean"], true);
        // De Morgan: not(a or b) -> and of negations
        let f = Filter::Not { filter: Box::new(Filter::or(vec![Filter::eq("lang", "en"), Filter::eq("year", 1)])) };
        assert_eq!(expr(&f, &k)["operator"], "And");
    }

    #[test]
    fn exists_covers_nested_paths() {
        let k = known(&[("meta.score", Kind::Number), ("meta2", Kind::Text)]);
        let e = expr(&Filter::Exists { field: "meta".into() }, &k);
        assert_eq!(e["operator"], "IsNull");
        assert_eq!(e["valueBoolean"], false);
        assert_eq!(e["path"], json!([prop_name("meta.score", Kind::Number)]));
    }

    #[test]
    fn unsupported_are_validation_errors() {
        let k = known(&[("a", Kind::Text)]);
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::Contains { field: "a".into(), value: json!(true) },
            Filter::Gt { field: "a".into(), value: f64::NAN },
        ] {
            assert!(matches!(to_weaviate_where(&f, &k), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }

    #[test]
    fn rendering_is_graphql_safe() {
        let w = json!({"operator": "And", "operands": [
            {"path": ["p"], "operator": "Equal", "valueText": "x\"} injected {"},
            {"path": ["q"], "operator": "GreaterThan", "valueNumber": 2.5}]});
        assert_eq!(
            render_where(&w),
            r#"{operator:And,operands:[{path:["p"],operator:Equal,valueText:"x\"} injected {"},{path:["q"],operator:GreaterThan,valueNumber:2.5}]}"#
        );
    }
}
