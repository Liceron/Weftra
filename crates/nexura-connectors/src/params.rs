//! Declarative operation parameters: one field table per operation drives validation
//! (unknown keys rejected, `loc: msg` messages), defaults and the JSON Schema.

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{ConnectorError, Result};

/// Element kind of an array field.
#[derive(Debug, Clone)]
pub enum Item {
    /// String items (optional max length in characters).
    Str(Option<usize>),
    /// Object items.
    Object,
    /// Any JSON value.
    Any,
    /// A spreadsheet row: array of `string|number|bool|null`.
    Row,
}

#[derive(Debug, Clone)]
enum Kind {
    Str,
    Int,
    Bool,
    Object,
    Any,
    Array(Item),
}

/// One parameter.
#[derive(Debug, Clone)]
pub struct Field {
    name: &'static str,
    kind: Kind,
    required: bool,
    default: Option<Value>,
    min: Option<i64>,
    max: Option<i64>,
    pattern: Option<(String, Regex)>,
    description: Option<&'static str>,
}

impl Field {
    fn base(name: &'static str, kind: Kind) -> Self {
        Self { name, kind, required: false, default: None, min: None, max: None, pattern: None, description: None }
    }
    /// String field (`min`/`max` are character counts).
    pub fn string(name: &'static str) -> Self {
        Self::base(name, Kind::Str)
    }
    /// Integer field (`min`/`max` are value bounds).
    pub fn integer(name: &'static str) -> Self {
        Self::base(name, Kind::Int)
    }
    /// Boolean field.
    pub fn boolean(name: &'static str) -> Self {
        Self::base(name, Kind::Bool)
    }
    /// Object field.
    pub fn object(name: &'static str) -> Self {
        Self::base(name, Kind::Object)
    }
    /// Any JSON value.
    pub fn any(name: &'static str) -> Self {
        Self::base(name, Kind::Any)
    }
    /// Array field (`min`/`max` are item counts).
    pub fn array(name: &'static str, item: Item) -> Self {
        Self::base(name, Kind::Array(item))
    }
    /// Mark required.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    /// Lower bound.
    pub fn min(mut self, n: i64) -> Self {
        self.min = Some(n);
        self
    }
    /// Upper bound.
    pub fn max(mut self, n: i64) -> Self {
        self.max = Some(n);
        self
    }
    /// Both bounds.
    pub fn range(self, lo: i64, hi: i64) -> Self {
        self.min(lo).max(hi)
    }
    /// Default value used when the key is absent.
    pub fn default(mut self, v: Value) -> Self {
        self.default = Some(v);
        self
    }
    /// Regex the whole string must match (include `^`/`$` anchors).
    pub fn pattern(mut self, p: &str) -> Self {
        self.pattern = Some((p.to_string(), Regex::new(p).expect("valid field pattern")));
        self
    }
    /// Description for the JSON schema.
    pub fn describe(mut self, d: &'static str) -> Self {
        self.description = Some(d);
        self
    }
    /// The parameter name.
    pub fn name(&self) -> &'static str {
        self.name
    }

    fn schema(&self) -> Value {
        let mut s = Map::new();
        match &self.kind {
            Kind::Str => {
                s.insert("type".into(), json!("string"));
                if let Some(m) = self.min {
                    s.insert("minLength".into(), json!(m));
                }
                if let Some(m) = self.max {
                    s.insert("maxLength".into(), json!(m));
                }
                if let Some((src, _)) = &self.pattern {
                    s.insert("pattern".into(), json!(src));
                }
            }
            Kind::Int => {
                s.insert("type".into(), json!("integer"));
                if let Some(m) = self.min {
                    s.insert("minimum".into(), json!(m));
                }
                if let Some(m) = self.max {
                    s.insert("maximum".into(), json!(m));
                }
            }
            Kind::Bool => {
                s.insert("type".into(), json!("boolean"));
            }
            Kind::Object => {
                s.insert("type".into(), json!("object"));
            }
            Kind::Any => {}
            Kind::Array(item) => {
                s.insert("type".into(), json!("array"));
                s.insert(
                    "items".into(),
                    match item {
                        Item::Str(Some(m)) => json!({"type": "string", "maxLength": m}),
                        Item::Str(None) => json!({"type": "string"}),
                        Item::Object => json!({"type": "object"}),
                        Item::Any => json!({}),
                        Item::Row => json!({"type": "array", "items": {"type": ["string", "number", "boolean", "null"]}}),
                    },
                );
                if let Some(m) = self.min {
                    s.insert("minItems".into(), json!(m));
                }
                if let Some(m) = self.max {
                    s.insert("maxItems".into(), json!(m));
                }
            }
        }
        if let Some(d) = &self.default {
            s.insert("default".into(), d.clone());
        }
        if let Some(d) = self.description {
            s.insert("description".into(), json!(d));
        }
        Value::Object(s)
    }

    fn check(&self, v: &Value, errs: &mut Vec<String>) {
        let n = self.name;
        match (&self.kind, v) {
            (Kind::Any, _) => {}
            (Kind::Str, Value::String(s)) => {
                let len = s.chars().count() as i64;
                if let Some(m) = self.min {
                    if len < m {
                        errs.push(format!("{n}: String should have at least {m} characters"));
                    }
                }
                if let Some(m) = self.max {
                    if len > m {
                        errs.push(format!("{n}: String should have at most {m} characters"));
                    }
                }
                if let Some((src, re)) = &self.pattern {
                    if !re.is_match(s) {
                        errs.push(format!("{n}: String should match pattern '{src}'"));
                    }
                }
            }
            (Kind::Str, _) => errs.push(format!("{n}: Input should be a valid string")),
            (Kind::Int, Value::Number(num)) => match num.as_i64() {
                Some(i) => {
                    if let Some(m) = self.min {
                        if i < m {
                            errs.push(format!("{n}: Input should be greater than or equal to {m}"));
                        }
                    }
                    if let Some(m) = self.max {
                        if i > m {
                            errs.push(format!("{n}: Input should be less than or equal to {m}"));
                        }
                    }
                }
                None => errs.push(format!("{n}: Input should be a valid integer")),
            },
            (Kind::Int, _) => errs.push(format!("{n}: Input should be a valid integer")),
            (Kind::Bool, Value::Bool(_)) => {}
            (Kind::Bool, _) => errs.push(format!("{n}: Input should be a valid boolean")),
            (Kind::Object, Value::Object(_)) => {}
            (Kind::Object, _) => errs.push(format!("{n}: Input should be a valid dictionary")),
            (Kind::Array(item), Value::Array(a)) => {
                let len = a.len() as i64;
                if let Some(m) = self.min {
                    if len < m {
                        errs.push(format!("{n}: List should have at least {m} items"));
                    }
                }
                if let Some(m) = self.max {
                    if len > m {
                        errs.push(format!("{n}: List should have at most {m} items"));
                    }
                }
                for (i, x) in a.iter().enumerate() {
                    let ok = match (item, x) {
                        (Item::Str(max), Value::String(s)) => max.is_none_or(|m| s.chars().count() <= m),
                        (Item::Object, Value::Object(_)) | (Item::Any, _) => true,
                        (Item::Row, Value::Array(cells)) => cells.iter().all(|c| !c.is_array() && !c.is_object()),
                        _ => false,
                    };
                    if !ok {
                        errs.push(format!("{n}.{i}: invalid item"));
                    }
                }
            }
            (Kind::Array(_), _) => errs.push(format!("{n}: Input should be a valid list")),
        }
    }
}

/// An operation's parameter table.
#[derive(Debug, Clone, Default)]
pub struct ParamSpec {
    fields: Vec<Field>,
}

impl ParamSpec {
    /// Build from fields.
    pub fn new(fields: Vec<Field>) -> Self {
        Self { fields }
    }
    /// The fields.
    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    /// JSON Schema (`additionalProperties: false`).
    pub fn json_schema(&self) -> Value {
        let props: Map<String, Value> = self.fields.iter().map(|f| (f.name.to_string(), f.schema())).collect();
        let required: Vec<&str> = self.fields.iter().filter(|f| f.required).map(|f| f.name).collect();
        json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
    }

    /// Validate `input` (must be an object or null), reject unknown keys, apply defaults.
    pub fn validate(&self, input: &Value) -> Result<Params> {
        let empty = Map::new();
        let obj = match input {
            Value::Object(m) => m,
            Value::Null => &empty,
            _ => return Err(ConnectorError::invalid_params("invalid params (params: Input should be a valid dictionary)")),
        };
        let mut errs: Vec<String> = Vec::new();
        let mut out = Map::new();
        for k in obj.keys() {
            if !self.fields.iter().any(|f| f.name == k) {
                errs.push(format!("{k}: Extra inputs are not permitted"));
            }
        }
        for f in &self.fields {
            match obj.get(f.name) {
                Some(Value::Null) | None => {
                    if f.required {
                        errs.push(format!("{}: Field required", f.name));
                    } else if let Some(d) = &f.default {
                        out.insert(f.name.to_string(), d.clone());
                    }
                }
                Some(v) => {
                    f.check(v, &mut errs);
                    out.insert(f.name.to_string(), v.clone());
                }
            }
        }
        if errs.is_empty() {
            Ok(Params(out))
        } else {
            Err(ConnectorError::invalid_params(format!("invalid params ({})", errs.join("; "))))
        }
    }
}

/// Validated parameters.
#[derive(Debug, Clone, Default)]
pub struct Params(pub Map<String, Value>);

impl Params {
    /// Raw value.
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.0.get(k)
    }
    /// String value.
    pub fn str(&self, k: &str) -> Option<&str> {
        self.0.get(k).and_then(Value::as_str)
    }
    /// Required string (validated earlier, so absence is a programming error mapped to INVALID_PARAMS).
    pub fn req_str(&self, k: &str) -> Result<&str> {
        self.str(k).ok_or_else(|| ConnectorError::invalid_params(format!("invalid params ({k}: Field required)")))
    }
    /// Integer value.
    pub fn int(&self, k: &str) -> Option<i64> {
        self.0.get(k).and_then(Value::as_i64)
    }
    /// Integer with fallback.
    pub fn int_or(&self, k: &str, d: i64) -> i64 {
        self.int(k).unwrap_or(d)
    }
    /// Boolean value.
    pub fn bool(&self, k: &str) -> Option<bool> {
        self.0.get(k).and_then(Value::as_bool)
    }
    /// Array value.
    pub fn arr(&self, k: &str) -> Option<&Vec<Value>> {
        self.0.get(k).and_then(Value::as_array)
    }
    /// Object value.
    pub fn obj(&self, k: &str) -> Option<&Map<String, Value>> {
        self.0.get(k).and_then(Value::as_object)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ParamSpec {
        ParamSpec::new(vec![
            Field::string("channel").min(1).max(5).required(),
            Field::integer("limit").range(1, 200).default(json!(50)),
            Field::array("labels", Item::Str(None)).max(2),
            Field::string("id").pattern("^[0-9]+$"),
        ])
    }

    #[test]
    fn defaults_and_ok() {
        let p = spec().validate(&json!({"channel": "C1"})).unwrap();
        assert_eq!(p.int("limit"), Some(50));
        assert_eq!(p.str("channel"), Some("C1"));
        assert!(p.get("labels").is_none());
    }

    #[test]
    fn rejects_extra_and_limits_with_loc_messages() {
        let e = spec().validate(&json!({"channel": "", "limit": 0, "zzz": 1, "labels": ["a", "b", "c"], "id": "x"})).unwrap_err();
        assert_eq!(e.code, crate::ErrorCode::InvalidParams);
        for frag in ["zzz: Extra inputs", "channel: String should have at least 1", "limit: Input should be greater than or equal to 1", "labels: List should have at most 2", "id: String should match"] {
            assert!(e.message.contains(frag), "{frag} in {}", e.message);
        }
        assert!(spec().validate(&json!({})).unwrap_err().message.contains("channel: Field required"));
        assert!(spec().validate(&json!({"channel": 5})).unwrap_err().message.contains("valid string"));
        assert!(spec().validate(&json!({"channel": "a", "limit": 1.5})).is_err());
        assert!(spec().validate(&json!({"channel": "a", "limit": "5"})).is_err());
        assert!(spec().validate(&json!([1])).is_err());
    }

    #[test]
    fn counts_characters_not_bytes() {
        let s = ParamSpec::new(vec![Field::string("t").max(2)]);
        s.validate(&json!({"t": "éé"})).unwrap();
        assert!(s.validate(&json!({"t": "ééé"})).is_err());
    }

    #[test]
    fn schema_reflects_limits() {
        let s = spec().json_schema();
        assert_eq!(s["properties"]["limit"]["maximum"], 200);
        assert_eq!(s["properties"]["channel"]["minLength"], 1);
        assert_eq!(s["required"], json!(["channel"]));
        assert_eq!(s["additionalProperties"], false);
    }
}
