//! Translation of the portable [`Filter`] into a PostgREST logic-tree query parameter over the
//! `metadata` jsonb column.
//!
//! Reference: PostgREST horizontal filtering and JSON path operators
//! <https://docs.postgrest.org/en/stable/references/api/tables_views.html> (`eq`, `neq`, `gt`,
//! `is.null`, `not.`, `and=(..)`, `or=(..)`, `in.(..)`, `cs`, `like`; `col->a->>b` paths; `->>`
//! compares as text, `->` yields jsonb and is needed for numbers).
//!
//! The whole tree becomes ONE parameter, `and=(..)` or `or=(..)`, so it can be used for search
//! (`POST /rpc/match_{t}`), `count` and `get`/`delete` alike.
//!
//! Semantics follow [`Filter::matches`], including records that lack a field: SQL three-valued
//! logic would drop NULLs from `neq`/`not`, so negation is pushed down to the leaves
//! (De Morgan) and every leaf has an explicit positive and negative form that treats a missing
//! path (SQL NULL) as "not equal / not matching".
//!
//! PostgREST cannot call `jsonb_typeof` or cast in filters, so two things are emulated with the
//! documented jsonb ordering `Object > Array > Boolean > Number > String > Null`:
//! numeric comparisons add a fence (`x < false` keeps only numbers, strings and null below it;
//! `x > -1.797e308` keeps only numbers above it). Known limits: string equality compares the `->>`
//! text form (a number `3` also matches the string `"3"`); numbers beyond +-1.797e308 are not
//! comparable. Value syntax of PostgREST (quoting, `*` in `like`) is untested against a live server.
//!
//! Validation errors: empty field names or segments, segments outside `[A-Za-z0-9_-]` or made only
//! of digits (PostgREST would read them as array indexes), null/array/object operands for
//! equality and `in`, non-finite numbers, `*` or `\` inside a `Contains` substring.

use nexura_core::{Filter, NexuraError, Result};
use serde_json::Value;

/// `-f64::MAX` as text: everything numeric is above it, strings and null are below.
const MIN_NUM: &str = "-1.7976931348623157e308";

/// A logic-tree node.
#[derive(Debug, Clone)]
enum Node {
    Leaf(String),
    And(Vec<Node>),
    Or(Vec<Node>),
}

impl Node {
    fn render(&self) -> String {
        match self {
            Node::Leaf(s) => s.clone(),
            Node::And(v) => format!("and({})", Node::join(v)),
            Node::Or(v) => format!("or({})", Node::join(v)),
        }
    }

    fn join(v: &[Node]) -> String {
        v.iter().map(Node::render).collect::<Vec<_>>().join(",")
    }
}

/// Positive (matches) and negative (does not match) form of a filter.
struct Pair {
    pos: Node,
    neg: Node,
}

fn always() -> Node {
    Node::Leaf("id.not.is.null".into()) // `id` is the primary key, never null
}

fn never() -> Node {
    Node::Leaf("id.is.null".into())
}

fn leaf(path: &str, op: &str, value: &str) -> Node {
    Node::Leaf(format!("{path}.{op}.{value}"))
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// jsonb (`->`) and text (`->>`) path expressions for `field`.
fn paths(field: &str) -> Result<(String, String)> {
    if field.is_empty() || field.split('.').any(str::is_empty) {
        return Err(NexuraError::validation(format!("Supabase filter: invalid field name '{field}'")));
    }
    let segs: Vec<&str> = field.split('.').collect();
    for s in &segs {
        if !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') || s.chars().all(|c| c.is_ascii_digit()) {
            return Err(NexuraError::validation(format!(
                "Supabase filter: path segment '{s}' of '{field}' must use [A-Za-z0-9_-] and not be all digits"
            )));
        }
    }
    let (last, init) = segs.split_last().expect("non-empty");
    let mut base = String::from("metadata");
    for s in init {
        base.push_str("->");
        base.push_str(s);
    }
    Ok((format!("{base}->{last}"), format!("{base}->>{last}")))
}

fn finite_num(n: f64) -> Result<String> {
    serde_json::Number::from_f64(n)
        .map(|n| n.to_string())
        .ok_or_else(|| NexuraError::validation("Supabase filter: comparison value must be a finite number"))
}

fn eq_pair(field: &str, v: &Value) -> Result<Pair> {
    let (j, t) = paths(field)?;
    Ok(match v {
        Value::String(s) => Pair {
            pos: leaf(&t, "eq", &quote(s)),
            neg: Node::Or(vec![leaf(&t, "is", "null"), leaf(&t, "neq", &quote(s))]),
        },
        Value::Number(_) | Value::Bool(_) => {
            let lit = v.to_string();
            Pair { pos: leaf(&j, "eq", &lit), neg: Node::Or(vec![leaf(&j, "is", "null"), leaf(&j, "neq", &lit)]) }
        }
        other => {
            let what = match other {
                Value::Null => "null",
                Value::Array(_) => "an array",
                _ => "an object",
            };
            return Err(NexuraError::validation(format!("Supabase filter: cannot compare {field} with {what}")));
        }
    })
}

fn flip(p: Pair) -> Pair {
    Pair { pos: p.neg, neg: p.pos }
}

fn cmp_pair(field: &str, op: &str, n: f64) -> Result<Pair> {
    let (j, _) = paths(field)?;
    let v = finite_num(n)?;
    let null = leaf(&j, "is", "null");
    // `up` ops need the "below booleans" fence; `down` ops need the "above strings" fence.
    let (inverse, fence_pos, fence_neg) = match op {
        "gt" => ("lte", leaf(&j, "lt", "false"), leaf(&j, "gte", "false")),
        "gte" => ("lt", leaf(&j, "lt", "false"), leaf(&j, "gte", "false")),
        "lt" => ("gte", leaf(&j, "gt", MIN_NUM), leaf(&j, "lte", MIN_NUM)),
        "lte" => ("gt", leaf(&j, "gt", MIN_NUM), leaf(&j, "lte", MIN_NUM)),
        other => unreachable!("comparison operator {other}"),
    };
    Ok(Pair {
        pos: Node::And(vec![leaf(&j, op, &v), fence_pos]),
        neg: Node::Or(vec![null, leaf(&j, inverse, &v), fence_neg]),
    })
}

fn like_pattern(needle: &str) -> Result<String> {
    if needle.contains('*') || needle.contains('\\') {
        return Err(NexuraError::validation("Supabase filter: Contains substring must not contain '*' or '\\'"));
    }
    let esc: String = needle.chars().flat_map(|c| if c == '%' || c == '_' { vec!['\\', c] } else { vec![c] }).collect();
    Ok(format!("*{esc}*"))
}

fn contains_pair(field: &str, v: &Value) -> Result<Pair> {
    let (j, t) = paths(field)?;
    if matches!(v, Value::Null | Value::Array(_) | Value::Object(_)) {
        return Err(NexuraError::validation(format!("Supabase filter: Contains on {field} needs a string, number or boolean operand")));
    }
    let member = quote(&serde_json::to_string(&Value::Array(vec![v.clone()])).expect("json"));
    let a_pos = leaf(&j, "cs", &member);
    let a_neg = Node::Or(vec![leaf(&j, "is", "null"), leaf(&j, "not.cs", &member)]);
    let Value::String(s) = v else {
        return Ok(Pair { pos: a_pos, neg: a_neg });
    };
    // string fields: substring match, restricted to jsonb strings by the "below numbers" fence
    let pat = quote(&like_pattern(s)?);
    let b_pos = Node::And(vec![leaf(&j, "lt", MIN_NUM), leaf(&t, "like", &pat)]);
    let b_neg = Node::Or(vec![leaf(&t, "is", "null"), leaf(&j, "gte", MIN_NUM), leaf(&t, "not.like", &pat)]);
    Ok(Pair { pos: Node::Or(vec![a_pos, b_pos]), neg: Node::And(vec![a_neg, b_neg]) })
}

fn compile(f: &Filter) -> Result<Pair> {
    Ok(match f {
        Filter::Eq { field, value } => eq_pair(field, value)?,
        Filter::Ne { field, value } => flip(eq_pair(field, value)?),
        Filter::In { field, values } => {
            let ps = values.iter().map(|v| eq_pair(field, v)).collect::<Result<Vec<_>>>()?;
            if ps.is_empty() {
                Pair { pos: never(), neg: always() }
            } else {
                Pair { pos: Node::Or(ps.iter().map(|p| p.pos.clone()).collect()), neg: Node::And(ps.into_iter().map(|p| p.neg).collect()) }
            }
        }
        Filter::Nin { field, values } => flip(compile(&Filter::In { field: field.clone(), values: values.clone() })?),
        Filter::Gt { field, value } => cmp_pair(field, "gt", *value)?,
        Filter::Gte { field, value } => cmp_pair(field, "gte", *value)?,
        Filter::Lt { field, value } => cmp_pair(field, "lt", *value)?,
        Filter::Lte { field, value } => cmp_pair(field, "lte", *value)?,
        Filter::Exists { field } => {
            let (j, _) = paths(field)?;
            Pair {
                pos: Node::And(vec![leaf(&j, "not.is", "null"), leaf(&j, "neq", "null")]),
                neg: Node::Or(vec![leaf(&j, "is", "null"), leaf(&j, "eq", "null")]),
            }
        }
        Filter::Contains { field, value } => contains_pair(field, value)?,
        Filter::And { filters } => {
            let ps = filters.iter().map(compile).collect::<Result<Vec<_>>>()?;
            if ps.is_empty() {
                Pair { pos: always(), neg: never() }
            } else {
                Pair { pos: Node::And(ps.iter().map(|p| p.pos.clone()).collect()), neg: Node::Or(ps.into_iter().map(|p| p.neg).collect()) }
            }
        }
        Filter::Or { filters } => {
            let ps = filters.iter().map(compile).collect::<Result<Vec<_>>>()?;
            if ps.is_empty() {
                Pair { pos: never(), neg: always() }
            } else {
                Pair { pos: Node::Or(ps.iter().map(|p| p.pos.clone()).collect()), neg: Node::And(ps.into_iter().map(|p| p.neg).collect()) }
            }
        }
        Filter::Not { filter } => flip(compile(filter)?),
    })
}

/// Translate `f` into one PostgREST query parameter `(name, value)`, where `name` is `and` or `or`
/// and `value` looks like `(metadata->>lang.eq."en",metadata->year.gt.2020)`. Values are not URL
/// encoded; the client encodes them.
pub fn to_postgrest_filter(f: &Filter) -> Result<(String, String)> {
    let node = compile(f)?.pos;
    Ok(match node {
        Node::And(v) => ("and".into(), format!("({})", Node::join(&v))),
        Node::Or(v) => ("or".into(), format!("({})", Node::join(&v))),
        Node::Leaf(s) => ("and".into(), format!("({s})")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(f: &Filter) -> String {
        let (k, v) = to_postgrest_filter(f).unwrap();
        format!("{k}={v}")
    }

    #[test]
    fn equality_by_type() {
        assert_eq!(t(&Filter::eq("lang", "en")), "and=(metadata->>lang.eq.\"en\")");
        assert_eq!(t(&Filter::eq("year", 2021)), "and=(metadata->year.eq.2021)");
        assert_eq!(t(&Filter::eq("flag", true)), "and=(metadata->flag.eq.true)");
        assert_eq!(t(&Filter::eq("meta.score", 9)), "and=(metadata->meta->score.eq.9)");
        assert_eq!(t(&Filter::eq("a.b.c", "x")), "and=(metadata->a->b->>c.eq.\"x\")");
    }

    #[test]
    fn negation_keeps_records_without_the_field() {
        assert_eq!(
            t(&Filter::Ne { field: "lang".into(), value: json!("en") }),
            "or=(metadata->>lang.is.null,metadata->>lang.neq.\"en\")"
        );
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::eq("lang", "en")) }),
            "or=(metadata->>lang.is.null,metadata->>lang.neq.\"en\")"
        );
        assert_eq!(
            t(&Filter::Nin { field: "lang".into(), values: vec![json!("en"), json!("fr")] }),
            "and=(or(metadata->>lang.is.null,metadata->>lang.neq.\"en\"),or(metadata->>lang.is.null,metadata->>lang.neq.\"fr\"))"
        );
    }

    #[test]
    fn in_and_empty_lists() {
        assert_eq!(
            t(&Filter::In { field: "y".into(), values: vec![json!(2020), json!(2022)] }),
            "or=(metadata->y.eq.2020,metadata->y.eq.2022)"
        );
        assert_eq!(t(&Filter::In { field: "y".into(), values: vec![] }), "and=(id.is.null)");
        assert_eq!(t(&Filter::Nin { field: "y".into(), values: vec![] }), "and=(id.not.is.null)");
        assert_eq!(t(&Filter::and(vec![])), "and=(id.not.is.null)");
        assert_eq!(t(&Filter::or(vec![])), "and=(id.is.null)");
    }

    #[test]
    fn numeric_comparisons_are_fenced_to_numbers() {
        assert_eq!(t(&Filter::Gt { field: "y".into(), value: 2020.0 }), "and=(metadata->y.gt.2020.0,metadata->y.lt.false)");
        assert_eq!(t(&Filter::Gte { field: "y".into(), value: 1.5 }), "and=(metadata->y.gte.1.5,metadata->y.lt.false)");
        assert_eq!(
            t(&Filter::Lt { field: "y".into(), value: 3.0 }),
            "and=(metadata->y.lt.3.0,metadata->y.gt.-1.7976931348623157e308)"
        );
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::Lte { field: "y".into(), value: 3.0 }) }),
            "or=(metadata->y.is.null,metadata->y.gt.3.0,metadata->y.lte.-1.7976931348623157e308)"
        );
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::Gt { field: "y".into(), value: 3.0 }) }),
            "or=(metadata->y.is.null,metadata->y.lte.3.0,metadata->y.gte.false)"
        );
    }

    #[test]
    fn exists() {
        assert_eq!(t(&Filter::Exists { field: "z".into() }), "and=(metadata->z.not.is.null,metadata->z.neq.null)");
        assert_eq!(
            t(&Filter::Not { filter: Box::new(Filter::Exists { field: "z".into() }) }),
            "or=(metadata->z.is.null,metadata->z.eq.null)"
        );
    }

    #[test]
    fn contains_array_membership_and_substring() {
        assert_eq!(
            t(&Filter::Contains { field: "tags".into(), value: json!("b") }),
            "or=(metadata->tags.cs.\"[\\\"b\\\"]\",and(metadata->tags.lt.-1.7976931348623157e308,metadata->>tags.like.\"*b*\"))"
        );
        assert_eq!(t(&Filter::Contains { field: "n".into(), value: json!(3) }), "and=(metadata->n.cs.\"[3]\")");
        let neg = t(&Filter::Not { filter: Box::new(Filter::Contains { field: "tags".into(), value: json!("a") }) });
        assert!(neg.starts_with("and=(or(metadata->tags.is.null,metadata->tags.not.cs."), "{neg}");
        assert!(neg.contains("metadata->>tags.not.like.\"*a*\""), "{neg}");
        // LIKE wildcards in the needle are escaped
        assert!(t(&Filter::Contains { field: "t".into(), value: json!("50%_off") }).contains("like.\"*50\\\\%\\\\_off*\""));
    }

    #[test]
    fn boolean_composition_pushes_negation_down() {
        let f = Filter::and(vec![
            Filter::or(vec![Filter::eq("a", "x"), Filter::eq("a", "y")]),
            Filter::Not { filter: Box::new(Filter::eq("b", "z")) },
        ]);
        assert_eq!(
            t(&f),
            "and=(or(metadata->>a.eq.\"x\",metadata->>a.eq.\"y\"),or(metadata->>b.is.null,metadata->>b.neq.\"z\"))"
        );
        // not(and(a, b)) = or(not a, not b)
        let g = Filter::Not { filter: Box::new(Filter::and(vec![Filter::eq("a", 1), Filter::eq("b", 2)])) };
        assert_eq!(
            t(&g),
            "or=(or(metadata->a.is.null,metadata->a.neq.1),or(metadata->b.is.null,metadata->b.neq.2))"
        );
    }

    #[test]
    fn hostile_values_are_quoted_and_names_rejected() {
        let s = t(&Filter::eq("k", "x\",metadata->z.eq.1)),(id.not.is.null"));
        assert_eq!(s, "and=(metadata->>k.eq.\"x\\\",metadata->z.eq.1)),(id.not.is.null\")");
        for bad in ["a,b", "a)", "a(b", "a b", "a\"b", "a:b", "a->b", "a*", "", "a..b", "12", "a.0"] {
            assert!(matches!(to_postgrest_filter(&Filter::eq(bad, 1)), Err(NexuraError::Validation(_))), "{bad:?}");
        }
        assert!(to_postgrest_filter(&Filter::eq("a-b_c.d1", 1)).is_ok());
    }

    #[test]
    fn unsupported_inputs_are_validation_errors() {
        for f in [
            Filter::eq("a", Value::Null),
            Filter::eq("a", json!([1])),
            Filter::eq("a", json!({"x": 1})),
            Filter::In { field: "a".into(), values: vec![json!(1), Value::Null] },
            Filter::Gt { field: "a".into(), value: f64::NAN },
            Filter::Lte { field: "a".into(), value: f64::INFINITY },
            Filter::Contains { field: "a".into(), value: Value::Null },
            Filter::Contains { field: "a".into(), value: json!(["x"]) },
            Filter::Contains { field: "a".into(), value: json!("wild*card") },
            Filter::Contains { field: "a".into(), value: json!("back\\slash") },
            Filter::Exists { field: String::new() },
            Filter::and(vec![Filter::Not { filter: Box::new(Filter::eq("a b", 1)) }]),
        ] {
            assert!(matches!(to_postgrest_filter(&f), Err(NexuraError::Validation(_))), "{f:?}");
        }
    }
}
