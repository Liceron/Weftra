//! Translation of the portable [`Filter`] into a SQL boolean expression over the `metadata`
//! `jsonb` column.
//!
//! Operators used: `#>` (path extraction), `->`, `jsonb_typeof`, `jsonb_array_elements`
//! (<https://www.postgresql.org/docs/current/functions-json.html>). Every user value (field
//! names, path segments, literals) is a bound parameter, never interpolated.
//!
//! Semantics match [`Filter::matches`]: nested fields `a.b` use the path `{a,b}` (a literal
//! top-level key `a.b` wins, like the reference); every leaf is two-valued (wrapped in
//! `COALESCE`/`CASE`) so `NOT` and `Ne`/`Nin` treat missing fields exactly like the reference.
//! Numeric comparison is guarded by `CASE WHEN jsonb_typeof(..) = 'number'` (SQL `AND` does not
//! guarantee evaluation order, so a bare cast could raise errors on non-numeric values).
//!
//! Validation errors: empty field names or path segments, non-finite numbers.

use nexura_core::{Filter, NexuraError, Result};
use serde_json::Value;

use crate::sql::SqlParam;

/// Translate `filter` into a SQL expression, appending bind parameters to `params`.
/// Placeholders continue from `params.len() + 1`.
pub fn to_sql_filter(filter: &Filter, params: &mut Vec<SqlParam>) -> Result<String> {
    translate(filter, params)
}

fn bind(params: &mut Vec<SqlParam>, p: SqlParam) -> usize {
    params.push(p);
    params.len()
}

/// SQL expression yielding the `jsonb` value of `field` (SQL NULL when missing).
fn value_expr(field: &str, params: &mut Vec<SqlParam>) -> Result<String> {
    if field.is_empty() || field.split('.').any(str::is_empty) {
        return Err(NexuraError::validation(format!("pgvector filter: invalid field name '{field}'")));
    }
    let segments: Vec<String> = field.split('.').map(str::to_string).collect();
    if segments.len() == 1 {
        let k = bind(params, SqlParam::Text(field.to_string()));
        return Ok(format!("(metadata -> ${k})"));
    }
    let lit = bind(params, SqlParam::Text(field.to_string()));
    let path = bind(params, SqlParam::TextArray(segments));
    Ok(format!("COALESCE(metadata -> ${lit}, metadata #> ${path}::text[])"))
}

fn json_param(params: &mut Vec<SqlParam>, v: &Value) -> Result<usize> {
    check_finite(v)?;
    Ok(bind(params, SqlParam::Text(v.to_string())))
}

fn check_finite(v: &Value) -> Result<()> {
    // serde_json cannot represent NaN/inf, so this only guards future changes; kept explicit.
    if let Value::Number(n) = v {
        if n.as_f64().is_some_and(|f| !f.is_finite()) {
            return Err(NexuraError::validation("pgvector filter: non-finite number"));
        }
    }
    Ok(())
}

fn in_list(field: &str, values: &[Value], params: &mut Vec<SqlParam>) -> Result<Option<String>> {
    if values.is_empty() {
        return Ok(None);
    }
    let v = value_expr(field, params)?;
    let items = values.iter().map(|x| json_param(params, x).map(|i| format!("${i}::jsonb"))).collect::<Result<Vec<_>>>()?;
    Ok(Some(format!("COALESCE({v} IN ({}), false)", items.join(", "))))
}

fn translate(f: &Filter, params: &mut Vec<SqlParam>) -> Result<String> {
    Ok(match f {
        Filter::Eq { field, value } => {
            let v = value_expr(field, params)?;
            let p = json_param(params, value)?;
            format!("COALESCE({v} = ${p}::jsonb, false)")
        }
        Filter::Ne { field, value } => {
            let v = value_expr(field, params)?;
            let p = json_param(params, value)?;
            format!("COALESCE({v} <> ${p}::jsonb, true)")
        }
        Filter::In { field, values } => in_list(field, values, params)?.unwrap_or_else(|| "false".into()),
        Filter::Nin { field, values } => match in_list(field, values, params)? {
            Some(e) => format!("(NOT {e})"),
            None => "true".into(),
        },
        Filter::Gt { field, value } => cmp(field, ">", *value, params)?,
        Filter::Gte { field, value } => cmp(field, ">=", *value, params)?,
        Filter::Lt { field, value } => cmp(field, "<", *value, params)?,
        Filter::Lte { field, value } => cmp(field, "<=", *value, params)?,
        Filter::Exists { field } => {
            let v = value_expr(field, params)?;
            format!("COALESCE(jsonb_typeof({v}) <> 'null', false)")
        }
        Filter::Contains { field, value } => {
            let v = value_expr(field, params)?;
            let elem = json_param(params, value)?;
            let string_branch = match value {
                Value::String(s) => {
                    let sp = bind(params, SqlParam::Text(s.clone()));
                    format!("position(${sp}::text in ({v} #>> '{{}}')) > 0")
                }
                _ => "false".to_string(),
            };
            format!(
                "(CASE jsonb_typeof({v}) WHEN 'array' THEN EXISTS (SELECT 1 FROM jsonb_array_elements({v}) AS e(x) WHERE e.x = ${elem}::jsonb) \
                 WHEN 'string' THEN {string_branch} ELSE false END)"
            )
        }
        Filter::And { filters } => join(filters, " AND ", "true", params)?,
        Filter::Or { filters } => join(filters, " OR ", "false", params)?,
        Filter::Not { filter } => format!("(NOT {})", translate(filter, params)?),
    })
}

fn join(filters: &[Filter], sep: &str, empty: &str, params: &mut Vec<SqlParam>) -> Result<String> {
    if filters.is_empty() {
        return Ok(empty.to_string());
    }
    let parts = filters.iter().map(|f| translate(f, params)).collect::<Result<Vec<_>>>()?;
    Ok(format!("({})", parts.join(sep)))
}

fn cmp(field: &str, op: &str, n: f64, params: &mut Vec<SqlParam>) -> Result<String> {
    if !n.is_finite() {
        return Err(NexuraError::validation("pgvector filter: non-finite number"));
    }
    let v = value_expr(field, params)?;
    let p = bind(params, SqlParam::Text(format!("{n}")));
    Ok(format!("(CASE WHEN jsonb_typeof({v}) = 'number' THEN ({v} #>> '{{}}')::numeric {op} ${p}::numeric ELSE false END)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(f: &Filter) -> (String, Vec<SqlParam>) {
        let mut p = Vec::new();
        let s = to_sql_filter(f, &mut p).unwrap();
        (s, p)
    }
    fn text(s: &str) -> SqlParam {
        SqlParam::Text(s.into())
    }

    #[test]
    fn eq_flat_and_nested() {
        let (s, p) = t(&Filter::eq("lang", "en"));
        assert_eq!(s, "COALESCE((metadata -> $1) = $2::jsonb, false)");
        assert_eq!(p, vec![text("lang"), text("\"en\"")]);
        let (s, p) = t(&Filter::eq("meta.score", 9));
        assert_eq!(s, "COALESCE(COALESCE(metadata -> $1, metadata #> $2::text[]) = $3::jsonb, false)");
        assert_eq!(p, vec![text("meta.score"), SqlParam::TextArray(vec!["meta".into(), "score".into()]), text("9")]);
        let (_, p) = t(&Filter::eq("flag", true));
        assert_eq!(p[1], text("true"));
        let (_, p) = t(&Filter::Eq { field: "n".into(), value: Value::Null });
        assert_eq!(p[1], text("null"));
    }

    #[test]
    fn values_never_inlined() {
        let evil = "x'; DROP TABLE t; --";
        let (s, p) = t(&Filter::eq(evil, evil));
        assert!(!s.contains("DROP"), "{s}");
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn ne_in_nin() {
        let (s, _) = t(&Filter::Ne { field: "a".into(), value: json!("x") });
        assert_eq!(s, "COALESCE((metadata -> $1) <> $2::jsonb, true)");
        let (s, p) = t(&Filter::In { field: "y".into(), values: vec![json!(1), json!("b")] });
        assert_eq!(s, "COALESCE((metadata -> $1) IN ($2::jsonb, $3::jsonb), false)");
        assert_eq!(p, vec![text("y"), text("1"), text("\"b\"")]);
        let (s, _) = t(&Filter::Nin { field: "y".into(), values: vec![json!(1)] });
        assert_eq!(s, "(NOT COALESCE((metadata -> $1) IN ($2::jsonb), false))");
        assert_eq!(t(&Filter::In { field: "y".into(), values: vec![] }).0, "false");
        assert_eq!(t(&Filter::Nin { field: "y".into(), values: vec![] }).0, "true");
    }

    #[test]
    fn numeric_comparisons_are_type_guarded() {
        for (f, op) in [
            (Filter::Gt { field: "year".into(), value: 2020.0 }, ">"),
            (Filter::Gte { field: "year".into(), value: 2020.0 }, ">="),
            (Filter::Lt { field: "year".into(), value: 2020.0 }, "<"),
            (Filter::Lte { field: "year".into(), value: 2020.5 }, "<="),
        ] {
            let (s, p) = t(&f);
            assert!(s.starts_with("(CASE WHEN jsonb_typeof((metadata -> $1)) = 'number' THEN"), "{s}");
            assert!(s.contains(&format!("::numeric {op} $2::numeric ELSE false END)")), "{s}");
            assert_eq!(p.len(), 2);
        }
        assert_eq!(t(&Filter::Lte { field: "y".into(), value: 2020.5 }).1[1], text("2020.5"));
        assert_eq!(t(&Filter::Gt { field: "y".into(), value: 2020.0 }).1[1], text("2020"));
    }

    #[test]
    fn exists_and_contains() {
        let (s, _) = t(&Filter::Exists { field: "tags".into() });
        assert_eq!(s, "COALESCE(jsonb_typeof((metadata -> $1)) <> 'null', false)");
        let (s, p) = t(&Filter::Contains { field: "tags".into(), value: json!("b") });
        assert!(s.contains("WHEN 'array' THEN EXISTS (SELECT 1 FROM jsonb_array_elements((metadata -> $1)) AS e(x) WHERE e.x = $2::jsonb)"), "{s}");
        assert!(s.contains("WHEN 'string' THEN position($3::text in ((metadata -> $1) #>> '{}')) > 0"), "{s}");
        assert_eq!(p, vec![text("tags"), text("\"b\""), text("b")]);
        let (s, p) = t(&Filter::Contains { field: "tags".into(), value: json!(5) });
        assert!(s.contains("WHEN 'string' THEN false"), "{s}");
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn boolean_combinators() {
        let f = Filter::and(vec![Filter::or(vec![Filter::eq("a", 1), Filter::eq("b", 2)]), Filter::Not { filter: Box::new(Filter::eq("c", 3)) }]);
        let (s, p) = t(&f);
        assert_eq!(
            s,
            "((COALESCE((metadata -> $1) = $2::jsonb, false) OR COALESCE((metadata -> $3) = $4::jsonb, false)) \
             AND (NOT COALESCE((metadata -> $5) = $6::jsonb, false)))"
        );
        assert_eq!(p.len(), 6);
        assert_eq!(t(&Filter::and(vec![])).0, "true");
        assert_eq!(t(&Filter::or(vec![])).0, "false");
    }

    #[test]
    fn placeholders_continue_after_existing_params() {
        let mut p = vec![text("vec"), SqlParam::Int(5)];
        let s = to_sql_filter(&Filter::eq("a", 1), &mut p).unwrap();
        assert!(s.contains("$3") && s.contains("$4"), "{s}");
    }

    #[test]
    fn validation_errors() {
        for bad in ["", "a..b", ".a", "a."] {
            let mut p = Vec::new();
            let err = to_sql_filter(&Filter::eq(bad, 1), &mut p).unwrap_err();
            assert!(matches!(err, NexuraError::Validation(_)), "{bad}: {err}");
        }
        let mut p = Vec::new();
        assert!(matches!(to_sql_filter(&Filter::Gt { field: "a".into(), value: f64::NAN }, &mut p), Err(NexuraError::Validation(_))));
        assert!(to_sql_filter(&Filter::Lt { field: "a".into(), value: f64::INFINITY }, &mut p).is_err());
    }
}
