//! Shared JSON / table / text operations behind `DataOperations`, `DataFrameOperations` and the unified
//! `Operations` component (Langflow `data_operations.py`, `dataframe_operations.py`, `operations.py`).

use std::cmp::Ordering;

use weftra_core::value::{Data, Table};
use weftra_core::{ComponentContext, ComponentError, FlowValue};
use regex::Regex;
use serde_json::{json, Map, Value};

use super::jq;
use crate::util::*;

fn err(msg: impl Into<String>) -> ComponentError {
    ComponentError::build(msg)
}

/// The operation name of a `SortableListInput` value (`[{"name": ..}]`, or a plain string).
pub(crate) fn operation_name(ctx: &ComponentContext, field: &str) -> String {
    let v = match ctx.input(field) {
        Some(v) => v.to_json_value(),
        None => return String::new(),
    };
    operation_name_of(&v)
}

/// [`operation_name`] on a raw field value.
pub(crate) fn operation_name_of(v: &Value) -> String {
    match v {
        Value::Array(a) => a.first().map(|x| x.get("name").and_then(Value::as_str).or_else(|| x.as_str()).unwrap_or("").to_owned()).unwrap_or_default(),
        Value::Object(o) => o.get("name").and_then(Value::as_str).unwrap_or("").to_owned(),
        Value::String(s) => serde_json::from_str::<Value>(s).ok().filter(|x| x.is_array() || x.is_object()).map(|x| operation_name_of(&x)).unwrap_or_else(|| s.clone()),
        _ => String::new(),
    }
}

/// String items of a list field (`select_keys_input`, `columns_to_select`, ...).
pub(crate) fn string_list(ctx: &ComponentContext, field: &str) -> Vec<String> {
    ctx.list(field)
        .iter()
        .flat_map(|v| match v.to_json_value() {
            Value::Array(a) => a.into_iter().map(|x| json_to_string(&x)).collect::<Vec<_>>(),
            other => vec![json_to_string(&other)],
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// The merged object of a dict field (a `DictInput` with `is_list`: one or several objects).
pub(crate) fn dict_field(ctx: &ComponentContext, field: &str) -> Map<String, Value> {
    let mut out = Map::new();
    let mut add = |v: Value| {
        if let Value::Object(o) = v {
            out.extend(o);
        }
    };
    match ctx.input(field) {
        Some(FlowValue::List(l)) => l.iter().for_each(|x| add(x.to_json_value())),
        Some(FlowValue::Data(d)) => add(Value::Object(d.data.clone())),
        Some(v) => match v.to_json_value() {
            Value::Array(a) => a.into_iter().for_each(&mut add),
            other => add(other),
        },
        None => {}
    }
    out
}

// ---------------------------------------------------------------------------------------------
// JSON operations
// ---------------------------------------------------------------------------------------------

/// Every path of a JSON value in jq syntax (`.a`, `.a.b`, `.list[0]`), as the Path Selection dropdown.
pub(crate) fn extract_all_paths(v: &Value, path: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                let p = if path.is_empty() { format!(".{k}") } else { format!("{path}.{k}") };
                out.push(p.clone());
                extract_all_paths(x, &p, out);
            }
        }
        Value::Array(a) if !a.is_empty() => {
            let p = format!("{path}[0]");
            out.push(p.clone());
            extract_all_paths(&a[0], &p, out);
        }
        _ => {}
    }
}

fn remove_keys_recursive(v: &Value, keys: &[String]) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| !keys.contains(k)).map(|(k, x)| (k.clone(), remove_keys_recursive(x, keys))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(|x| remove_keys_recursive(x, keys)).collect()),
        other => other.clone(),
    }
}

fn rename_keys_recursive(v: &Value, map: &Map<String, Value>) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (map.get(k).map(json_to_string).unwrap_or_else(|| k.clone()), rename_keys_recursive(x, map))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(|x| rename_keys_recursive(x, map)).collect()),
        other => other.clone(),
    }
}

/// Python `ast.literal_eval` of strings that look like literals (dicts, lists, tuples, quoted strings,
/// `True`/`False`/`None`, numbers); anything else stays unchanged.
pub(crate) fn recursive_eval(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), recursive_eval(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(recursive_eval).collect()),
        Value::String(s) => {
            let t = s.trim();
            let looks = t.starts_with(['{', '[', '(', '\'', '"']) || matches!(t.to_lowercase().as_str(), "true" | "false" | "none") || (!t.is_empty() && t.replace('.', "").chars().all(|c| c.is_ascii_digit()));
            if looks {
                parse_python_literal(t).unwrap_or_else(|| v.clone())
            } else {
                v.clone()
            }
        }
        other => other.clone(),
    }
}

/// A small parser for Python literals (`{'a': (1, True)}`), the subset `ast.literal_eval` accepts.
pub(crate) fn parse_python_literal(s: &str) -> Option<Value> {
    struct P<'a> {
        c: &'a [u8],
        i: usize,
    }
    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.c.len() && (self.c[self.i] as char).is_whitespace() {
                self.i += 1;
            }
        }
        fn value(&mut self) -> Option<Value> {
            self.ws();
            let ch = *self.c.get(self.i)? as char;
            match ch {
                '{' => {
                    self.i += 1;
                    let mut m = Map::new();
                    loop {
                        self.ws();
                        if self.c.get(self.i) == Some(&b'}') {
                            self.i += 1;
                            return Some(Value::Object(m));
                        }
                        let k = self.value()?;
                        self.ws();
                        if self.c.get(self.i) != Some(&b':') {
                            return None;
                        }
                        self.i += 1;
                        let v = self.value()?;
                        m.insert(json_to_string(&k), v);
                        self.ws();
                        match self.c.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b'}') => {}
                            _ => return None,
                        }
                    }
                }
                '[' | '(' => {
                    let close = if ch == '[' { b']' } else { b')' };
                    self.i += 1;
                    let mut a = Vec::new();
                    loop {
                        self.ws();
                        if self.c.get(self.i) == Some(&close) {
                            self.i += 1;
                            return Some(Value::Array(a));
                        }
                        a.push(self.value()?);
                        self.ws();
                        match self.c.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(x) if *x == close => {}
                            _ => return None,
                        }
                    }
                }
                '\'' | '"' => {
                    let q = ch as u8;
                    self.i += 1;
                    let mut out = Vec::new();
                    while self.i < self.c.len() && self.c[self.i] != q {
                        if self.c[self.i] == b'\\' && self.i + 1 < self.c.len() {
                            self.i += 1;
                            out.push(match self.c[self.i] {
                                b'n' => b'\n',
                                b't' => b'\t',
                                other => other,
                            });
                        } else {
                            out.push(self.c[self.i]);
                        }
                        self.i += 1;
                    }
                    self.i += 1;
                    Some(Value::String(String::from_utf8(out).ok()?))
                }
                _ => {
                    let start = self.i;
                    while self.i < self.c.len() && !b",:]})".contains(&self.c[self.i]) && !(self.c[self.i] as char).is_whitespace() {
                        self.i += 1;
                    }
                    let tok = std::str::from_utf8(&self.c[start..self.i]).ok()?;
                    match tok {
                        "True" => Some(Value::Bool(true)),
                        "False" => Some(Value::Bool(false)),
                        "None" => Some(Value::Null),
                        t => {
                            if let Ok(i) = t.parse::<i64>() {
                                Some(json!(i))
                            } else {
                                t.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number)
                            }
                        }
                    }
                }
            }
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return Some(v);
    }
    let mut p = P { c: s.as_bytes(), i: 0 };
    let v = p.value()?;
    p.ws();
    (p.i >= p.c.len()).then_some(v)
}

/// Run one JSON operation of `DataOperations` / `Operations` on the `data` items.
pub(crate) fn json_operation(op: &str, ctx: &ComponentContext, items: &[Data], data_edges: usize) -> Result<Data, ComponentError> {
    let single = |name: &str| -> Result<&Data, ComponentError> {
        if items.len() > 1 {
            return Err(err(format!("{name} operation is not supported for multiple data objects.")));
        }
        if op != "Combine" && data_edges > 1 {
            return Err(err(format!("{name} operation is not supported for multiple data objects. Connect one JSON input, or use Combine.")));
        }
        items.first().ok_or_else(|| ComponentError::MissingInput("data".into()))
    };
    match op {
        "Select Keys" => {
            let d = single("Select Keys")?;
            let keys = string_list(ctx, "select_keys_input");
            if keys == ["data"] {
                if let Some(Value::Object(inner)) = d.data.get("data") {
                    return Ok(Data::from_map(inner.clone()));
                }
            }
            if !keys.iter().all(|k| d.data.contains_key(k)) {
                return Err(err(format!("Select key not found in data. Available keys: {:?}", d.data.keys().collect::<Vec<_>>())));
            }
            Ok(Data::from_map(d.data.iter().filter(|(k, _)| keys.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect()))
        }
        "Literal Eval" => {
            let d = single("Literal Eval")?;
            match recursive_eval(&Value::Object(d.data.clone())) {
                Value::Object(m) => Ok(Data { data: m, ..d.clone() }),
                _ => Ok(d.clone()),
            }
        }
        "Combine" => {
            if items.len() <= 1 {
                return Ok(items.first().cloned().unwrap_or_else(|| Data::from_map(Map::new())));
            }
            let mut combined = Map::new();
            for d in items {
                for (k, v) in &d.data {
                    match combined.get_mut(k) {
                        None => {
                            combined.insert(k.clone(), v.clone());
                        }
                        Some(Value::Array(existing)) => match v {
                            Value::Array(more) => existing.extend(more.iter().cloned()),
                            other => existing.push(other.clone()),
                        },
                        Some(existing) => {
                            let prev = existing.take();
                            *existing = match v {
                                Value::Array(more) => Value::Array(std::iter::once(prev).chain(more.iter().cloned()).collect()),
                                other => Value::Array(vec![prev, other.clone()]),
                            };
                        }
                    }
                }
            }
            Ok(Data::from_map(combined))
        }
        "Append or Update" => {
            let d = single("Append or Update")?;
            let mut m = d.data.clone();
            m.extend(dict_field(ctx, "append_update_data"));
            Ok(Data::from_map(m))
        }
        "Remove Keys" => {
            let d = single("Remove Keys")?;
            let keys = string_list(ctx, "remove_keys_input");
            match remove_keys_recursive(&Value::Object(d.data.clone()), &keys) {
                Value::Object(m) => Ok(Data::from_map(m)),
                _ => Ok(Data::default()),
            }
        }
        "Rename Keys" => {
            let d = single("Rename Keys")?;
            match rename_keys_recursive(&Value::Object(d.data.clone()), &dict_field(ctx, "rename_keys_input")) {
                Value::Object(m) => Ok(Data::from_map(m)),
                _ => Ok(Data::default()),
            }
        }
        "Path Selection" => {
            single("Path Selection")?;
            let path = opt(ctx, "selected_key")?;
            let (Some(d), Some(path)) = (items.first(), path) else {
                return Ok(Data::from_map([("error".to_owned(), json!("Missing input data or selected key."))].into_iter().collect()));
            };
            match jq::run(&path, &Value::Object(d.data.clone())) {
                Ok(r) => Ok(match r.into_iter().next().unwrap_or(Value::Null) {
                    Value::Object(m) => Data::from_map(m),
                    other => Data::from_map([("result".to_owned(), other)].into_iter().collect()),
                }),
                Err(e) => {
                    ctx.set_status(json!(format!("Error: {e}")));
                    Ok(Data::from_map([("error".to_owned(), json!(e))].into_iter().collect()))
                }
            }
        }
        "JQ Expression" => {
            let d = single("JQ Expression")?;
            let q = opt(ctx, "query")?.ok_or_else(|| err("JSON Query is required and cannot be blank."))?;
            let results = jq::run(&q, &Value::Object(d.data.clone())).map_err(|e| err(format!("JSON Query error: {e}")))?;
            let result = match results.len() {
                0 => return Err(err("JSON Query error: No result from JSON query.")),
                1 => results.into_iter().next().unwrap_or(Value::Null),
                _ => Value::Array(results),
            };
            match result {
                Value::Null => Err(err("JSON Query error: JSON query returned null/None. Check if the path exists in your data.")),
                Value::Object(m) => Ok(Data::from_map(m)),
                other => Ok(Data::from_map([("result".to_owned(), other)].into_iter().collect())),
            }
        }
        other => Err(err(format!("The '{other}' operation is not supported by the JSON Operations component."))),
    }
}

// ---------------------------------------------------------------------------------------------
// Table operations
// ---------------------------------------------------------------------------------------------

fn column_is_numeric(t: &Table, col: &str) -> bool {
    let mut any = false;
    for r in &t.rows {
        match r.get(col) {
            Some(Value::Number(_)) => any = true,
            None | Some(Value::Null) => {}
            _ => return false,
        }
    }
    any
}

fn need_column(t: &Table, col: &str) -> Result<(), ComponentError> {
    if t.columns.iter().any(|c| c == col) || t.rows.iter().any(|r| r.contains_key(col)) {
        Ok(())
    } else {
        Err(err(format!("Column '{col}' not found. Available columns: {}", t.columns.join(", "))))
    }
}

fn cell_eq(cell: Option<&Value>, value: &str, numeric: bool) -> bool {
    match (cell, numeric, value.trim().parse::<f64>()) {
        (Some(Value::Number(n)), true, Ok(f)) => n.as_f64() == Some(f),
        (Some(c), _, _) => json_to_string(c) == value,
        (None, _, _) => false,
    }
}

fn cmp_cells(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    match (a, b) {
        (None | Some(Value::Null), None | Some(Value::Null)) => Ordering::Equal,
        (None | Some(Value::Null), _) => Ordering::Greater,
        (_, None | Some(Value::Null)) => Ordering::Less,
        (Some(x), Some(y)) => jq::compare(x, y),
    }
}

fn rebuild(rows: Vec<Map<String, Value>>, columns: &[String]) -> Table {
    let mut t = Table::from_rows(rows);
    // keep the input column order first
    let mut cols: Vec<String> = columns.iter().filter(|c| t.columns.contains(c)).cloned().collect();
    for c in &t.columns {
        if !cols.contains(c) {
            cols.push(c.clone());
        }
    }
    t.columns = cols;
    t
}

/// Merge two tables like pandas `merge` (overlapping columns are combined left-first).
pub(crate) fn merge_tables(left: &Table, right: &Table, on: Option<&str>, how: &str) -> Result<Table, ComponentError> {
    if let Some(on) = on {
        if !left.columns.iter().any(|c| c == on) {
            return Err(err(format!("Column '{on}' not found in left DataFrame. Available: {:?}", left.columns)));
        }
        if !right.columns.iter().any(|c| c == on) {
            return Err(err(format!("Column '{on}' not found in right DataFrame. Available: {:?}", right.columns)));
        }
    }
    let overlap: Vec<String> = left.columns.iter().filter(|c| right.columns.contains(c) && Some(c.as_str()) != on).cloned().collect();
    let combine = |l: Option<&Map<String, Value>>, r: Option<&Map<String, Value>>| -> Map<String, Value> {
        let mut m = Map::new();
        for c in &left.columns {
            m.insert(c.clone(), l.and_then(|x| x.get(c)).cloned().unwrap_or(Value::Null));
        }
        for c in &right.columns {
            let rv = r.and_then(|x| x.get(c)).cloned().unwrap_or(Value::Null);
            // the key column and overlapping columns combine left-first (pandas `combine_first`)
            if Some(c.as_str()) == on || overlap.contains(c) {
                if m.get(c).is_none_or(Value::is_null) {
                    m.insert(c.clone(), rv);
                }
            } else {
                m.insert(c.clone(), rv);
            }
        }
        m
    };
    let mut rows = Vec::new();
    match on {
        Some(on) => {
            let key = |r: &Map<String, Value>| r.get(on).cloned().unwrap_or(Value::Null);
            let mut right_used = vec![false; right.rows.len()];
            if how == "right" {
                for r in &right.rows {
                    let matches: Vec<&Map<String, Value>> = left.rows.iter().filter(|l| key(l) == key(r)).collect();
                    if matches.is_empty() {
                        rows.push(combine(None, Some(r)));
                    }
                    for l in matches {
                        rows.push(combine(Some(l), Some(r)));
                    }
                }
            } else {
                for l in &left.rows {
                    let mut matched = false;
                    for (j, r) in right.rows.iter().enumerate() {
                        if key(l) == key(r) {
                            matched = true;
                            right_used[j] = true;
                            rows.push(combine(Some(l), Some(r)));
                        }
                    }
                    if !matched && (how == "left" || how == "outer") {
                        rows.push(combine(Some(l), None));
                    }
                }
                if how == "outer" {
                    for (j, r) in right.rows.iter().enumerate() {
                        if !right_used[j] {
                            rows.push(combine(None, Some(r)));
                        }
                    }
                }
            }
        }
        None => {
            let n = match how {
                "left" => left.rows.len(),
                "right" => right.rows.len(),
                "outer" => left.rows.len().max(right.rows.len()),
                _ => left.rows.len().min(right.rows.len()),
            };
            for i in 0..n {
                rows.push(combine(left.rows.get(i), right.rows.get(i)));
            }
        }
    }
    let mut cols = left.columns.clone();
    for c in &right.columns {
        if !cols.contains(c) {
            cols.push(c.clone());
        }
    }
    Ok(Table { columns: cols, rows })
}

/// Run one table operation. `tables` are the `df` inputs (several for Concatenate).
pub(crate) fn table_operation(op: &str, ctx: &ComponentContext, tables: &[Table]) -> Result<Table, ComponentError> {
    if op == "Merge" {
        let left = ctx.input("left_dataframe").map(FlowValue::to_table).transpose()?;
        let right = ctx.input("right_dataframe").map(FlowValue::to_table).transpose()?;
        let Some(left) = left else { return Ok(Table::default()) };
        let Some(right) = right else { return Ok(left) };
        let on = opt(ctx, "merge_on_column")?;
        return merge_tables(&left, &right, on.as_deref(), &text_or(ctx, "merge_how", "inner")?);
    }
    if op == "Concatenate" {
        let mut rows = Vec::new();
        let mut cols: Vec<String> = Vec::new();
        for t in tables {
            for c in &t.columns {
                if !cols.contains(c) {
                    cols.push(c.clone());
                }
            }
            rows.extend(t.rows.iter().cloned());
        }
        return Ok(rebuild(rows, &cols));
    }
    let mut t = tables.first().cloned().unwrap_or_default();
    if op.is_empty() {
        return Ok(t);
    }
    let col = || -> Result<String, ComponentError> { opt(ctx, "column_name")?.ok_or_else(|| ComponentError::MissingInput("column_name".into())) };
    match op {
        "Filter" => {
            let c = col()?;
            need_column(&t, &c)?;
            let value = text_or(ctx, "filter_value", "")?;
            let numeric = column_is_numeric(&t, &c);
            let op = text_or(ctx, "filter_operator", "equals")?;
            let num = value.trim().parse::<f64>().ok();
            t.rows.retain(|r| {
                let cell = r.get(&c);
                let s = cell.map(json_to_string).unwrap_or_default();
                match op.as_str() {
                    "not equals" => !cell_eq(cell, &value, numeric),
                    "contains" => s.contains(&value),
                    "not contains" => !s.contains(&value),
                    "starts with" => s.starts_with(&value),
                    "ends with" => s.ends_with(&value),
                    "greater than" | "less than" => {
                        let ord = match (num, cell.and_then(Value::as_f64)) {
                            (Some(n), Some(x)) => x.partial_cmp(&n),
                            (Some(_), None) => None,
                            (None, _) => Some(s.as_str().cmp(value.as_str())),
                        };
                        if op == "greater than" { ord == Some(Ordering::Greater) } else { ord == Some(Ordering::Less) }
                    }
                    _ => cell_eq(cell, &value, numeric),
                }
            });
        }
        "Sort" => {
            let c = col()?;
            need_column(&t, &c)?;
            let asc = bool_or(ctx, "ascending", true)?;
            t.rows.sort_by(|a, b| {
                let o = cmp_cells(a.get(&c), b.get(&c));
                let nulls = a.get(&c).is_none_or(Value::is_null) || b.get(&c).is_none_or(Value::is_null);
                if asc || nulls { o } else { o.reverse() }
            });
        }
        "Drop Column" => {
            let c = col()?;
            need_column(&t, &c)?;
            t.columns.retain(|x| *x != c);
            t.rows.iter_mut().for_each(|r| {
                r.remove(&c);
            });
        }
        "Rename Column" => {
            let c = col()?;
            need_column(&t, &c)?;
            let new = text_or(ctx, "new_column_name", "")?;
            t.columns.iter_mut().filter(|x| **x == c).for_each(|x| *x = new.clone());
            t.rows = t.rows.into_iter().map(|r| r.into_iter().map(|(k, v)| (if k == c { new.clone() } else { k }, v)).collect()).collect();
        }
        "Add Column" => {
            let name = text_or(ctx, "new_column_name", "")?;
            let value = text_or(ctx, "new_column_value", "")?;
            if !t.columns.contains(&name) {
                t.columns.push(name.clone());
            }
            t.rows.iter_mut().for_each(|r| {
                r.insert(name.clone(), json!(value));
            });
        }
        "Select Columns" => {
            let cols: Vec<String> = string_list(ctx, "columns_to_select").into_iter().map(|c| c.trim().to_owned()).collect();
            for c in &cols {
                need_column(&t, c)?;
            }
            t.rows = t.rows.into_iter().map(|r| cols.iter().map(|c| (c.clone(), r.get(c).cloned().unwrap_or(Value::Null))).collect()).collect();
            t.columns = cols;
        }
        "Head" | "Tail" => {
            let n = int_or(ctx, "num_rows", 5)?;
            let len = t.rows.len() as i64;
            let n = if n < 0 { (len + n).max(0) } else { n.min(len) } as usize;
            t.rows = if op == "Head" { t.rows.into_iter().take(n).collect() } else { t.rows.split_off(t.rows.len() - n) };
        }
        "Replace Value" => {
            let c = col()?;
            need_column(&t, &c)?;
            let from = text_or(ctx, "replace_value", "")?;
            let to = text_or(ctx, "replacement_value", "")?;
            let numeric = column_is_numeric(&t, &c);
            let to_v = match (numeric, to.trim().parse::<i64>(), to.trim().parse::<f64>()) {
                (true, Ok(i), _) => json!(i),
                (true, _, Ok(f)) => json!(f),
                _ => json!(to),
            };
            for r in &mut t.rows {
                if cell_eq(r.get(&c), &from, numeric) {
                    r.insert(c.clone(), to_v.clone());
                }
            }
        }
        "Drop Duplicates" => {
            let c = col()?;
            need_column(&t, &c)?;
            let mut seen: Vec<Value> = Vec::new();
            t.rows.retain(|r| {
                let v = r.get(&c).cloned().unwrap_or(Value::Null);
                if seen.contains(&v) {
                    false
                } else {
                    seen.push(v);
                    true
                }
            });
        }
        other => return Err(err(format!("Unsupported operation: {other}"))),
    }
    Ok(t)
}

// ---------------------------------------------------------------------------------------------
// Text operations (the unified `Operations` semantics)
// ---------------------------------------------------------------------------------------------

/// Word / character / line counts (`Word Count`).
pub(crate) fn word_count(ctx: &ComponentContext, text: &str) -> Result<Map<String, Value>, ComponentError> {
    let mut m = Map::new();
    let empty = text.trim().is_empty();
    if bool_or(ctx, "count_words", true)? {
        let words: Vec<&str> = text.split_whitespace().collect();
        let unique: std::collections::HashSet<&&str> = words.iter().collect();
        m.insert("word_count".into(), json!(if empty { 0 } else { words.len() }));
        m.insert("unique_words".into(), json!(if empty { 0 } else { unique.len() }));
    }
    if bool_or(ctx, "count_characters", true)? {
        m.insert("character_count".into(), json!(if empty { 0 } else { text.chars().count() }));
        m.insert("character_count_no_spaces".into(), json!(if empty { 0 } else { text.chars().filter(|c| *c != ' ').count() }));
    }
    if bool_or(ctx, "count_lines", true)? {
        let lines: Vec<&str> = text.split('\n').collect();
        m.insert("line_count".into(), json!(if empty { 0 } else { lines.len() }));
        m.insert("non_empty_lines".into(), json!(if empty { 0 } else { lines.iter().filter(|l| !l.trim().is_empty()).count() }));
    }
    Ok(m)
}

fn python_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_cased = false;
    for c in s.chars() {
        if c.is_alphabetic() {
            if prev_cased {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            prev_cased = true;
        } else {
            out.push(c);
            prev_cased = false;
        }
    }
    out
}

/// Text operations returning text (Case Conversion, Replace, Extract, Head, Tail, Strip, Join, Clean).
pub(crate) fn text_operation(op: &str, ctx: &ComponentContext, text: &str) -> Result<String, ComponentError> {
    if text.is_empty() && op != "Text Join" {
        return Ok(String::new());
    }
    Ok(match op {
        "Case Conversion" => match text_or(ctx, "case_type", "lowercase")?.as_str() {
            "uppercase" => text.to_uppercase(),
            "title" => python_title(text),
            "capitalize" => {
                let mut c = text.chars();
                match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                    None => String::new(),
                }
            }
            "swapcase" => text.chars().flat_map(|c| if c.is_lowercase() { c.to_uppercase().collect::<Vec<_>>() } else { c.to_lowercase().collect() }).collect(),
            "lowercase" => text.to_lowercase(),
            _ => text.to_owned(),
        },
        "Text Replace" => {
            let search = text_or(ctx, "search_pattern", "")?;
            if search.is_empty() {
                return Ok(text.to_owned());
            }
            let rep = text_or(ctx, "replacement_text", "")?;
            if bool_or(ctx, "use_regex", false)? {
                match Regex::new(&search) {
                    Ok(re) => re.replace_all(text, rep.replace('\\', "$").as_str()).into_owned(),
                    Err(e) => {
                        ctx.log("text_replace", json!(format!("Invalid regex pattern: {e}")));
                        text.to_owned()
                    }
                }
            } else {
                text.replace(&search, &rep)
            }
        }
        "Text Extract" => {
            let pat = text_or(ctx, "extract_pattern", "")?;
            if pat.is_empty() {
                return Ok(String::new());
            }
            let max = int_or(ctx, "max_matches", 10)?;
            let re = Regex::new(&pat).map_err(|e| err(format!("Invalid regex pattern '{pat}': {e}")))?;
            let all: Vec<String> = re
                .captures_iter(text)
                .map(|c| match c.len() {
                    1 => c.get(0).map(|m| m.as_str().to_owned()).unwrap_or_default(),
                    2 => c.get(1).map(|m| m.as_str().to_owned()).unwrap_or_default(),
                    _ => format!("({})", (1..c.len()).map(|i| format!("'{}'", c.get(i).map(|m| m.as_str()).unwrap_or(""))).collect::<Vec<_>>().join(", ")),
                })
                .collect();
            let taken: Vec<String> = if max > 0 { all.into_iter().take(max as usize).collect() } else { all };
            taken.join("\n")
        }
        "Text Head" | "Text Tail" => {
            let field = if op == "Text Head" { "head_characters" } else { "tail_characters" };
            let n = int_or(ctx, field, 100)?;
            if n < 0 {
                return Err(err(format!("{} must be a non-negative integer, got {n}", if op == "Text Head" { "Characters from Start" } else { "Characters from End" })));
            }
            let n = n as usize;
            let len = text.chars().count();
            if op == "Text Head" { text.chars().take(n).collect() } else { text.chars().skip(len.saturating_sub(n)).collect() }
        }
        "Text Strip" => {
            let chars: Vec<char> = text_or(ctx, "strip_characters", "")?.chars().collect();
            let pred = |c: char| if chars.is_empty() { c.is_whitespace() } else { chars.contains(&c) };
            match text_or(ctx, "strip_mode", "both")?.as_str() {
                "left" => text.trim_start_matches(pred).to_owned(),
                "right" => text.trim_end_matches(pred).to_owned(),
                _ => text.trim_matches(pred).to_owned(),
            }
        }
        "Text Join" => {
            let second = text_or(ctx, "text_input_2", "")?;
            match (text.is_empty(), second.is_empty()) {
                (false, false) => format!("{text}\n{second}"),
                (false, true) => text.to_owned(),
                _ => second,
            }
        }
        "Text Clean" => {
            let mut t = text.to_owned();
            if bool_or(ctx, "remove_extra_spaces", true)? {
                t = Regex::new(r"[^\S\n]+").map(|re| re.replace_all(&t, " ").into_owned()).unwrap_or(t);
            }
            if bool_or(ctx, "remove_special_chars", false)? {
                t = t.chars().filter(|c| c.is_alphanumeric() || *c == '_' || c.is_whitespace()).collect();
            }
            if bool_or(ctx, "remove_empty_lines", false)? {
                t = t.split('\n').filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
            }
            t
        }
        _ => text.to_owned(),
    })
}

/// `Text to DataFrame`: markdown-style table text to a table (numeric columns converted).
pub(crate) fn text_to_table(ctx: &ComponentContext, text: &str) -> Result<Table, ComponentError> {
    let sep = text_or(ctx, "table_separator", "|")?;
    let sep = if sep.is_empty() { "|".to_owned() } else { sep };
    let header = bool_or(ctx, "has_header", true)?;
    let lines: Vec<&str> = text.trim().split('\n').map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return Ok(Table::default());
    }
    let delim = Regex::new(r"^:?-+:?$").map_err(|e| err(e.to_string()))?;
    let sep_chars: Vec<char> = sep.chars().collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let cleaned = l.trim_matches(|c| sep_chars.contains(&c));
        let cells: Vec<String> = cleaned.split(sep.as_str()).map(|c| c.trim().to_owned()).collect();
        if header && i == 1 && cells.iter().all(|c| delim.is_match(c)) {
            continue;
        }
        rows.push(cells);
    }
    let (columns, body): (Vec<String>, Vec<Vec<String>>) = if header {
        let h = rows.remove(0);
        for (i, r) in rows.iter().enumerate() {
            if r.len() != h.len() {
                return Err(err(format!(
                    "Header mismatch: {} column(s) in header vs {} column(s) in data row {}. Please ensure the header has the same number of columns as your data.",
                    h.len(),
                    r.len(),
                    i + 1
                )));
            }
        }
        (h, rows)
    } else {
        let max = rows.iter().map(Vec::len).max().unwrap_or(0);
        ((0..max).map(|i| format!("col_{i}")).collect(), rows)
    };
    let numeric: Vec<bool> = (0..columns.len()).map(|i| !body.is_empty() && body.iter().all(|r| r.get(i).is_some_and(|c| c.parse::<f64>().is_ok()))).collect();
    let rows = body
        .iter()
        .map(|r| {
            columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cell = r.get(i).cloned().unwrap_or_default();
                    let v = if numeric[i] {
                        cell.parse::<i64>().map(|n| json!(n)).unwrap_or_else(|_| cell.parse::<f64>().map(|f| json!(f)).unwrap_or(json!(cell)))
                    } else {
                        json!(cell)
                    };
                    (c.clone(), v)
                })
                .collect()
        })
        .collect();
    Ok(Table { columns, rows })
}
