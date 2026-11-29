//! The `œ`-escaped handle codec used by React Flow edges.
//!
//! React Flow handle ids must be strings, so Langflow serialises the handle object to JSON with
//! sorted keys and replaces every `"` with `œ` (U+0153). Python-written files additionally carry
//! `json.dumps` spacing (`": "`, `", "`). This module encodes to and decodes from both variants.

use serde::Serialize;
use serde_json::Value;

use crate::error::{FlowError, Result};
use crate::wire::{SourceHandle, TargetHandle};

/// The escape character that replaces `"` in handle strings.
pub const HANDLE_QUOTE: char = 'œ';

/// Default edge-id prefix produced by the React Flow 11 UI.
pub const EDGE_PREFIX_REACTFLOW: &str = "reactflow__edge-";
/// Edge-id prefix produced by xyflow 12.
pub const EDGE_PREFIX_XY: &str = "xy-edge__";

/// Whitespace variant of the encoded handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HandleStyle {
    /// No whitespace (what the frontend puts in the edge `id`).
    #[default]
    Compact,
    /// Python `json.dumps` spacing (`": "` / `", "`), as stored in the starter files' handle fields.
    Spaced,
}

fn write_value(v: &Value, style: HandleStyle, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                    if style == HandleStyle::Spaced {
                        out.push(' ');
                    }
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                if style == HandleStyle::Spaced {
                    out.push(' ');
                }
                write_value(&map[*k], style, out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                    if style == HandleStyle::Spaced {
                        out.push(' ');
                    }
                }
                write_value(x, style, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// Canonical JSON text of a value: keys sorted recursively, in the requested spacing.
pub fn canonical_json(v: &Value, style: HandleStyle) -> String {
    let mut s = String::new();
    write_value(v, style, &mut s);
    s
}

/// Encode any serialisable handle into the `œ` form.
pub fn encode_handle<T: Serialize>(handle: &T, style: HandleStyle) -> String {
    let v = serde_json::to_value(handle).unwrap_or(Value::Null);
    canonical_json(&v, style).replace('"', &HANDLE_QUOTE.to_string())
}

/// Decode a `œ`-escaped handle string into JSON. Tolerates both spacing variants and plain JSON.
pub fn decode_handle_value(s: &str) -> Result<Value> {
    let text = s.replace(HANDLE_QUOTE, "\"");
    serde_json::from_str(&text).map_err(|e| FlowError::Wire(format!("handle is not valid JSON after œ replacement: {e}")))
}

/// Decode a source handle string.
pub fn decode_source_handle(s: &str) -> Result<SourceHandle> {
    Ok(serde_json::from_value(decode_handle_value(s)?)?)
}

/// Decode a target handle string.
pub fn decode_target_handle(s: &str) -> Result<TargetHandle> {
    Ok(serde_json::from_value(decode_handle_value(s)?)?)
}

/// Encode a source handle.
pub fn encode_source_handle(h: &SourceHandle, style: HandleStyle) -> String {
    encode_handle(h, style)
}

/// Encode a target handle.
pub fn encode_target_handle(h: &TargetHandle, style: HandleStyle) -> String {
    encode_handle(h, style)
}

/// Build the edge id the frontend would produce: `prefix + source + enc(sh) + "-" + target + enc(th)`.
pub fn edge_id(prefix: &str, source: &str, source_handle: &SourceHandle, target: &str, target_handle: &TargetHandle) -> String {
    format!(
        "{prefix}{source}{}-{target}{}",
        encode_source_handle(source_handle, HandleStyle::Compact),
        encode_target_handle(target_handle, HandleStyle::Compact)
    )
}

/// Parsed legacy pipe handle, e.g. `BaseLoader;BaseOutputParser|documents|PromptTemplate-zmTlD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyHandle {
    /// Type names (first segment split on `;`).
    pub types: Vec<String>,
    /// Second segment: the target parameter (or output name for source handles).
    pub param: Option<String>,
    /// Third segment: node id, when present.
    pub node_id: Option<String>,
}

/// Parse a legacy pipe handle. Returns `None` when the string contains no `|`.
pub fn parse_legacy_handle(s: &str) -> Option<LegacyHandle> {
    if !s.contains('|') {
        return None;
    }
    let mut parts = s.split('|');
    let types = parts.next().unwrap_or("").split(';').filter(|t| !t.is_empty()).map(str::to_owned).collect();
    let param = parts.next().map(str::to_owned).filter(|p| !p.is_empty());
    let node_id = parts.next().map(str::to_owned).filter(|p| !p.is_empty());
    Some(LegacyHandle { types, param, node_id })
}
