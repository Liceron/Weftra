//! Wire format of the component worker protocol (spec 10, 2.8): JSON lines over the worker's
//! stdin/stdout, and the tagged encoding of the values that may cross the process boundary.
//!
//! Requests are `{"id": <u64>, "op": "<op>", ...}`; responses echo the id and are either
//! `{"id", "ok": true, ...result}` or `{"id", "ok": false, "error": "<message>", "traceback": "<text>"}`.
//! A worker answers one request at a time, in order, and exits when its stdin closes.
//!
//! Values are `{"type": <tag>, "value": <json>}` with tags `null`, `text`, `number`, `bool`, `json`,
//! `message` (Langflow `Message` JSON), `data` (`{data, text_key, default_value}`), `dataframe` (array of
//! row objects), `list` (array of tagged values) and, for inputs only, `secret` (the plain string of a
//! secret input; the worker hands it to the component like Langflow does). Handles (LanguageModel, Tool,
//! Embeddings, VectorStore, Retriever, Memory) cannot cross the boundary and fail with an error naming
//! the type.

use indexmap::IndexMap;
use weftra_core::value::{Data, LfMessage, Table};
use weftra_core::{ComponentError, FlowValue};
use serde_json::{json, Map, Value};

/// Protocol version spoken by this server (`hello` must report it).
pub const PROTOCOL_VERSION: u64 = 1;

/// What may cross the boundary (used in error messages).
pub const SUPPORTED_VALUES: &str = "text, numbers, bools, JSON, Message, Data, DataFrame";

fn handle_error(what: &str, v: &FlowValue) -> ComponentError {
    let ty = v.type_names().into_iter().next().unwrap_or_else(|| v.kind().to_owned());
    ComponentError::build(format!("{what} carries a {ty} value, which cannot cross the component worker boundary (supported: {SUPPORTED_VALUES})"))
}

/// Encode one value. Secrets are encoded in clear (`secret`) and their text is pushed to `secrets` so that
/// errors coming back can be scrubbed.
pub fn encode_value(v: &FlowValue, what: &str, secrets: &mut Vec<String>) -> Result<Value, ComponentError> {
    Ok(match v {
        FlowValue::Null => json!({"type": "null"}),
        FlowValue::Text(s) => json!({"type": "text", "value": s}),
        FlowValue::Number(n) => json!({"type": "number", "value": n}),
        FlowValue::Bool(b) => json!({"type": "bool", "value": b}),
        FlowValue::Json(j) => json!({"type": "json", "value": j}),
        FlowValue::Message(m) => json!({"type": "message", "value": m.to_json()}),
        FlowValue::Data(d) => json!({"type": "data", "value": {"data": d.data, "text_key": d.text_key, "default_value": d.default_value}}),
        FlowValue::Table(t) => json!({"type": "dataframe", "value": t.to_json()}),
        FlowValue::List(items) => {
            let enc: Result<Vec<Value>, _> = items.iter().map(|x| encode_value(x, what, secrets)).collect();
            json!({"type": "list", "value": enc?})
        }
        FlowValue::Secret(s) => {
            if !s.expose().is_empty() {
                secrets.push(s.expose().to_owned());
            }
            json!({"type": "secret", "value": s.expose()})
        }
        FlowValue::Tools(t) if t.is_empty() => json!({"type": "list", "value": []}),
        other => return Err(handle_error(what, other)),
    })
}

/// Encode a component's resolved inputs (`{name: tagged value}`), collecting secret texts.
pub fn encode_inputs(inputs: &IndexMap<String, FlowValue>, secrets: &mut Vec<String>) -> Result<Map<String, Value>, ComponentError> {
    let mut out = Map::new();
    for (k, v) in inputs {
        out.insert(k.clone(), encode_value(v, &format!("input '{k}'"), secrets)?);
    }
    Ok(out)
}

/// Decode one value a worker returned.
pub fn decode_value(v: &Value, what: &str) -> Result<FlowValue, ComponentError> {
    let bad = |detail: &str| ComponentError::build(format!("{what}: {detail}"));
    let Some(obj) = v.as_object() else { return Err(bad("malformed value (expected {type, value})")) };
    let tag = obj.get("type").and_then(Value::as_str).ok_or_else(|| bad("malformed value (no type)"))?;
    let val = obj.get("value").cloned().unwrap_or(Value::Null);
    Ok(match tag {
        "null" => FlowValue::Null,
        "text" => FlowValue::Text(val.as_str().ok_or_else(|| bad("text value is not a string"))?.to_owned()),
        "number" => match val {
            Value::Number(n) => FlowValue::Number(n),
            _ => return Err(bad("number value is not a number")),
        },
        "bool" => FlowValue::Bool(val.as_bool().ok_or_else(|| bad("bool value is not a boolean"))?),
        "json" => FlowValue::Json(val),
        "message" => {
            let mut m: LfMessage = serde_json::from_value(val).map_err(|e| bad(&format!("invalid Message: {e}")))?;
            m.session_id = m.session_id.filter(|s| !s.is_empty());
            FlowValue::Message(m)
        }
        "data" => {
            let o = val.as_object().ok_or_else(|| bad("Data value is not an object"))?;
            let data = match o.get("data") {
                Some(Value::Object(m)) => m.clone(),
                None | Some(Value::Null) => Map::new(),
                Some(_) => return Err(bad("Data.data is not an object")),
            };
            let text_key = o.get("text_key").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("text").to_owned();
            let default_value = o.get("default_value").and_then(Value::as_str).unwrap_or("").to_owned();
            FlowValue::Data(Data { text_key, data, default_value })
        }
        "dataframe" => {
            let rows = val.as_array().ok_or_else(|| bad("DataFrame value is not an array of rows"))?;
            let rows: Result<Vec<Map<String, Value>>, _> = rows.iter().map(|r| r.as_object().cloned().ok_or_else(|| bad("DataFrame row is not an object"))).collect();
            FlowValue::Table(Table::from_rows(rows?))
        }
        "list" => {
            let items = val.as_array().ok_or_else(|| bad("list value is not an array"))?;
            FlowValue::List(items.iter().map(|x| decode_value(x, what)).collect::<Result<_, _>>()?)
        }
        other => return Err(bad(&format!("unsupported value type '{other}' (supported: {SUPPORTED_VALUES})"))),
    })
}

/// Replace every secret text in `s` with `*****`.
pub fn scrub(s: &str, secrets: &[String]) -> String {
    let mut out = s.to_owned();
    let mut sorted: Vec<&String> = secrets.iter().filter(|x| !x.is_empty()).collect();
    sorted.sort_by_key(|x| std::cmp::Reverse(x.len()));
    for sec in sorted {
        out = out.replace(sec.as_str(), weftra_core::value::REDACTED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use weftra_core::value::Secret;

    #[test]
    fn values_round_trip_through_the_tagged_encoding() {
        let mut secrets = vec![];
        let mut msg = LfMessage::new("hi").with_sender("User", "Ann");
        msg.session_id = Some("s1".into());
        let mut data = Data::from_text("doc");
        data.data.insert("score".into(), json!(0.5));
        let table = Table::from_rows(vec![data.data.clone()]);
        let cases = vec![
            FlowValue::Null,
            FlowValue::Text("t".into()),
            FlowValue::Number(7.into()),
            FlowValue::Bool(true),
            FlowValue::Json(json!({"a": [1, 2]})),
            FlowValue::Message(msg),
            FlowValue::Data(data),
            FlowValue::Table(table),
            FlowValue::List(vec![FlowValue::Text("a".into()), FlowValue::Number(1.into())]),
        ];
        for v in cases {
            let enc = encode_value(&v, "x", &mut secrets).unwrap();
            let back = decode_value(&enc, "x").unwrap();
            assert_eq!(back.to_json(), v.to_json(), "{enc}");
            assert_eq!(back.kind(), v.kind());
        }
        assert!(secrets.is_empty());
    }

    #[test]
    fn secrets_are_sent_in_clear_collected_and_scrubbed() {
        let mut secrets = vec![];
        let enc = encode_value(&FlowValue::Secret(Secret::new("sk-12345")), "input 'k'", &mut secrets).unwrap();
        assert_eq!(enc, json!({"type": "secret", "value": "sk-12345"}));
        assert_eq!(secrets, vec!["sk-12345"]);
        assert_eq!(scrub("key sk-12345 leaked", &secrets), "key ***** leaked");
        // secret is not an output type
        assert!(decode_value(&enc, "output 'o'").is_err());
    }

    struct NoRetriever;

    #[async_trait::async_trait]
    impl weftra_core::value::Retriever for NoRetriever {
        async fn retrieve(&self, _query: &str, _k: usize) -> Result<Vec<nexura_core::vectorstore::Document>, ComponentError> {
            Ok(vec![])
        }
    }

    #[test]
    fn handles_and_unknown_types_fail_naming_the_type() {
        let err = encode_value(&FlowValue::Retriever(std::sync::Arc::new(NoRetriever)), "input 'r'", &mut vec![]).unwrap_err().to_string();
        assert!(err.contains("input 'r'") && err.contains("Retriever") && err.contains("cannot cross"), "{err}");
        let nested = FlowValue::List(vec![FlowValue::Retriever(std::sync::Arc::new(NoRetriever))]);
        assert!(encode_value(&nested, "input 'r'", &mut vec![]).is_err());
        let err = decode_value(&json!({"type": "Tool", "value": {}}), "output 'o'").unwrap_err().to_string();
        assert!(err.contains("'Tool'") && err.contains("output 'o'"), "{err}");
        assert!(decode_value(&json!("bare"), "o").is_err());
        assert!(decode_value(&json!({"type": "dataframe", "value": [1]}), "o").is_err());
    }
}
