//! Build events: the NDJSON/SSE vocabulary of the Langflow v1 build flow.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

/// One output of a vertex as shown in `end_vertex`: `{message, type}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputValue {
    /// Serialised value (or `{errorMessage, stackTrace}` on error).
    pub message: Value,
    /// `text|message|object|array|record|stream|error|unknown`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// `ResultDataResponse`: the payload of `end_vertex.build_data.data` and of `/run` results.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ResultDataResponse {
    /// Serialised output values by output name.
    pub results: Map<String, Value>,
    /// Displayed outputs by output name.
    pub outputs: BTreeMap<String, OutputValue>,
    /// Log lines by output name.
    pub logs: Map<String, Value>,
    /// Artifacts of the vertex (`status`).
    pub message: Value,
    /// `{repr, raw, type}` per output.
    pub artifacts: Map<String, Value>,
    /// Build time in seconds.
    pub timedelta: Option<f64>,
    /// Human readable build time.
    pub duration: Option<String>,
    /// True when a frozen cache entry was used.
    pub used_frozen_result: bool,
    /// Token usage, when known.
    #[serde(default)]
    pub token_usage: Option<Value>,
}

/// `VertexBuildResponse`: the payload of `end_vertex.build_data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VertexBuildResponse {
    /// Vertex id.
    pub id: String,
    /// False when the build failed.
    pub valid: bool,
    /// Repr of the params, or the error message.
    pub params: String,
    /// Inactive vertices UNION conditionally excluded vertices.
    pub inactivated_vertices: Vec<String>,
    /// Vertices that became runnable.
    pub next_vertices_ids: Vec<String>,
    /// Same as `next_vertices_ids` (grouped nodes are ungrouped before the engine sees them).
    pub top_level_vertices: Vec<String>,
    /// ISO timestamp.
    pub timestamp: String,
    /// Result data.
    pub data: ResultDataResponse,
}

/// A build event with the exact v1 names and payloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum BuildEvent {
    /// First layer and the full run set.
    VerticesSorted {
        /// First layer.
        ids: Vec<String>,
        /// Every vertex that may run.
        to_run: Vec<String>,
    },
    /// `{}` for the global start, `{id}` for a vertex start.
    BuildStart {
        /// Vertex id, absent for the global event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A vertex finished.
    EndVertex {
        /// The vertex build response.
        build_data: Box<VertexBuildResponse>,
        /// Output metadata (`{output_name: {...}}`).
        output_meta: Value,
    },
    /// A chat message was stored/updated (full message dump).
    AddMessage(Value),
    /// One streamed chunk of the message `id`.
    Token {
        /// Text chunk.
        chunk: String,
        /// Message id.
        id: String,
    },
    /// A message was retracted.
    RemoveMessage {
        /// Message id.
        id: String,
    },
    /// Log lines.
    Log(Value),
    /// End of the build phase.
    BuildEnd {},
    /// Error message dump (`text`, `content_blocks`, ...).
    Error(Value),
    /// Terminal event.
    End {
        /// Sum of the vertex build durations; absent on cancel/disconnect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_duration: Option<f64>,
    },
    /// Human-in-the-loop pause (non-terminal).
    HumanInputRequired(Value),
    /// Normalised terminal component output (v2 `langflow` protocol).
    Output(Value),
    /// A warning.
    Warning {
        /// Message.
        message: String,
    },
    /// The run was cancelled.
    Cancelled {
        /// Why.
        reason: String,
    },
}

impl BuildEvent {
    /// The wire event name (`vertices_sorted`, `end_vertex`, ...).
    pub fn name(&self) -> &'static str {
        match self {
            BuildEvent::VerticesSorted { .. } => "vertices_sorted",
            BuildEvent::BuildStart { .. } => "build_start",
            BuildEvent::EndVertex { .. } => "end_vertex",
            BuildEvent::AddMessage(_) => "add_message",
            BuildEvent::Token { .. } => "token",
            BuildEvent::RemoveMessage { .. } => "remove_message",
            BuildEvent::Log(_) => "log",
            BuildEvent::BuildEnd {} => "build_end",
            BuildEvent::Error(_) => "error",
            BuildEvent::End { .. } => "end",
            BuildEvent::HumanInputRequired(_) => "human_input_required",
            BuildEvent::Output(_) => "output",
            BuildEvent::Warning { .. } => "warning",
            BuildEvent::Cancelled { .. } => "cancelled",
        }
    }
    /// `{"event": .., "data": ..}` as a JSON value.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
    /// NDJSON line of the v1 build stream: the JSON object followed by a blank line.
    pub fn to_ndjson(&self) -> String {
        format!("{}\n\n", self.to_value())
    }
    /// SSE frame (`id:` + `data:`), as used by `/api/v2/workflows` streams.
    pub fn to_sse(&self, id: u64) -> String {
        format!("id: {id}\ndata: {}\n\n", self.to_value())
    }
}

/// The v2 `output` event for an `end_vertex` of a terminal vertex (Langflow `build_terminal_output_event`):
/// `{component_id, type, status, display_name, content, metadata}`. `None` for any other event or a
/// non-terminal vertex. `type` = first declared output type lowercased, else the vertex type lowercased,
/// else `unknown`; `status` = `failed` for invalid builds or error outputs, else `completed`. Output
/// vertices carry their simplified content (message text, data / table value); other terminal vertices
/// carry content only for data/dataframe/table types.
pub fn terminal_output(event: &BuildEvent) -> Option<BuildEvent> {
    let BuildEvent::EndVertex { build_data, output_meta } = event else { return None };
    if !output_meta.get("is_terminal").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let component_id = output_meta.get("component_id").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&build_data.id).to_owned();
    if component_id.is_empty() {
        return None;
    }
    let vertex_type = output_meta.get("vertex_type").and_then(Value::as_str).unwrap_or("");
    let first_type = output_meta.get("output_types").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).filter(|s| !s.is_empty());
    let output_type = match (first_type, vertex_type) {
        (Some(t), _) => t.to_lowercase(),
        (None, v) if !v.is_empty() => v.to_lowercase(),
        _ => "unknown".to_owned(),
    };
    let is_output = output_meta.get("is_output").and_then(Value::as_bool).unwrap_or(false);
    let display_name = output_meta.get("display_name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(vertex_type).to_owned();
    let errored = build_data.data.outputs.values().any(|o| o.kind == "error");
    let status = if !build_data.valid || errored || output_type == "error" { "failed" } else { "completed" };
    // raw content: the displayed outputs (first one), as Langflow reads `data.outputs`
    let raw: Option<Value> = build_data.data.outputs.values().next().map(|o| o.message.clone()).or_else(|| build_data.data.results.values().next().cloned());
    let mut metadata = Map::new();
    metadata.insert("component_type".into(), Value::String(vertex_type.to_owned()));
    let content = match raw {
        Some(raw) if is_output || matches!(output_type.as_str(), "data" | "json" | "dataframe" | "table") => simplify_content(raw, &output_type),
        Some(Value::Object(m)) if output_type == "message" => {
            if let Some(src) = m.get("properties").and_then(|p| p.get("source")).filter(|s| s.is_object()) {
                metadata.insert("source".into(), src.clone());
            }
            Value::Null
        }
        _ => Value::Null,
    };
    let mut body = Map::new();
    body.insert("component_id".into(), Value::String(component_id));
    body.insert("type".into(), Value::String(output_type));
    body.insert("status".into(), Value::String(status.into()));
    body.insert("display_name".into(), Value::String(display_name));
    body.insert("content".into(), content);
    body.insert("metadata".into(), Value::Object(metadata));
    Some(BuildEvent::Output(Value::Object(body)))
}

fn simplify_content(raw: Value, output_type: &str) -> Value {
    match (output_type, &raw) {
        ("message" | "text", Value::Object(m)) => m.get("text").cloned().unwrap_or(raw),
        _ => raw,
    }
}

/// Receiver of build events. Implementations must not block.
pub trait EventSink: Send + Sync {
    /// Deliver one event.
    fn send(&self, event: BuildEvent);
    /// False when every event is dropped unseen: the engine then skips building payloads that exist
    /// only for events (`end_vertex` build data, redacted params). Defaults to true.
    fn is_active(&self) -> bool {
        true
    }
}

/// Sink that drops everything.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl EventSink for NullSink {
    fn send(&self, _event: BuildEvent) {}
    fn is_active(&self) -> bool {
        false
    }
}

/// Sink that records events in memory (tests, polling delivery).
#[derive(Debug, Default)]
pub struct VecSink {
    events: Mutex<Vec<BuildEvent>>,
}

impl VecSink {
    /// An empty sink.
    pub fn new() -> Self {
        Self::default()
    }
    /// Snapshot of the recorded events.
    pub fn events(&self) -> Vec<BuildEvent> {
        self.events.lock().map(|e| e.clone()).unwrap_or_default()
    }
    /// Remove and return the recorded events (polling delivery).
    pub fn drain(&self) -> Vec<BuildEvent> {
        self.events.lock().map(|mut e| std::mem::take(&mut *e)).unwrap_or_default()
    }
    /// Event names in order.
    pub fn names(&self) -> Vec<&'static str> {
        self.events().iter().map(BuildEvent::name).collect()
    }
}

impl EventSink for VecSink {
    fn send(&self, event: BuildEvent) {
        if let Ok(mut e) = self.events.lock() {
            e.push(event);
        }
    }
}

/// Sink backed by an unbounded channel (the server turns the receiver into NDJSON/SSE).
#[derive(Debug, Clone)]
pub struct ChannelSink {
    tx: mpsc::UnboundedSender<BuildEvent>,
}

impl ChannelSink {
    /// Create a sink and its receiver.
    pub fn new() -> (Self, mpsc::UnboundedReceiver<BuildEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }
}

impl EventSink for ChannelSink {
    fn send(&self, event: BuildEvent) {
        let _ = self.tx.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn event_wire_shapes_match_langflow() {
        let e = BuildEvent::BuildStart { id: None };
        assert_eq!(e.to_value(), json!({"event": "build_start", "data": {}}));
        let e = BuildEvent::BuildStart { id: Some("A-1".into()) };
        assert_eq!(e.to_value(), json!({"event": "build_start", "data": {"id": "A-1"}}));
        let e = BuildEvent::VerticesSorted { ids: vec!["a".into()], to_run: vec!["a".into(), "b".into()] };
        assert_eq!(e.to_value(), json!({"event": "vertices_sorted", "data": {"ids": ["a"], "to_run": ["a", "b"]}}));
        assert_eq!(BuildEvent::Token { chunk: "x".into(), id: "m".into() }.to_value(), json!({"event": "token", "data": {"chunk": "x", "id": "m"}}));
        assert_eq!(BuildEvent::BuildEnd {}.to_value(), json!({"event": "build_end", "data": {}}));
        assert_eq!(BuildEvent::End { build_duration: Some(1.5) }.to_value(), json!({"event": "end", "data": {"build_duration": 1.5}}));
        assert_eq!(BuildEvent::End { build_duration: None }.to_value(), json!({"event": "end", "data": {}}));
        assert_eq!(BuildEvent::AddMessage(json!({"text": "t"})).to_value(), json!({"event": "add_message", "data": {"text": "t"}}));
    }

    #[test]
    fn ndjson_and_sse_framing() {
        let e = BuildEvent::End { build_duration: None };
        assert_eq!(e.to_ndjson(), "{\"data\":{},\"event\":\"end\"}\n\n".replace("{\"data\":{},\"event\":\"end\"}", &e.to_value().to_string()));
        assert!(e.to_ndjson().ends_with("\n\n"));
        assert!(e.to_sse(7).starts_with("id: 7\ndata: {"));
        let back: BuildEvent = serde_json::from_value(e.to_value()).unwrap();
        assert_eq!(back, e);
    }

    fn end_vertex(valid: bool, terminal: bool, is_output: bool, types: &[&str], message: Value) -> BuildEvent {
        let mut data = ResultDataResponse::default();
        data.outputs.insert("message".into(), OutputValue { message, kind: "message".into() });
        BuildEvent::EndVertex {
            build_data: Box::new(VertexBuildResponse {
                id: "ChatOutput-1".into(),
                valid,
                params: String::new(),
                inactivated_vertices: vec![],
                next_vertices_ids: vec![],
                top_level_vertices: vec![],
                timestamp: String::new(),
                data,
            }),
            output_meta: json!({"component_id": "ChatOutput-1", "display_name": "Chat Output", "vertex_type": "ChatOutput", "is_output": is_output, "is_terminal": terminal, "output_types": types}),
        }
    }

    #[test]
    fn terminal_output_event_shape() {
        let ev = end_vertex(true, true, true, &["Message"], json!({"text": "hello", "sender": "Machine"}));
        let BuildEvent::Output(v) = terminal_output(&ev).unwrap() else { panic!() };
        assert_eq!(v, json!({"component_id": "ChatOutput-1", "type": "message", "status": "completed", "display_name": "Chat Output", "content": "hello", "metadata": {"component_type": "ChatOutput"}}));
        assert_eq!(terminal_output(&ev).unwrap().name(), "output");
        // non-terminal vertices emit nothing
        assert!(terminal_output(&end_vertex(true, false, true, &["Message"], json!({}))).is_none());
        // failed build
        let BuildEvent::Output(v) = terminal_output(&end_vertex(false, true, true, &["Message"], json!({"text": "x"}))).unwrap() else { panic!() };
        assert_eq!(v["status"], "failed");
        // no declared types: vertex type lowercased; non-output message vertices carry no content but the source
        let BuildEvent::Output(v) = terminal_output(&end_vertex(true, true, false, &[], json!({"text": "x", "properties": {"source": {"id": "a"}}}))).unwrap() else { panic!() };
        assert_eq!(v["type"], "chatoutput");
        let BuildEvent::Output(v) = terminal_output(&end_vertex(true, true, false, &["Message"], json!({"text": "x", "properties": {"source": {"id": "a"}}}))).unwrap() else { panic!() };
        assert_eq!(v["content"], Value::Null);
        assert_eq!(v["metadata"]["source"], json!({"id": "a"}));
        // other events
        assert!(terminal_output(&BuildEvent::BuildEnd {}).is_none());
    }

    #[test]
    fn vec_sink_records_and_drains() {
        let s = VecSink::new();
        s.send(BuildEvent::BuildEnd {});
        s.send(BuildEvent::Warning { message: "w".into() });
        assert_eq!(s.names(), vec!["build_end", "warning"]);
        assert_eq!(s.drain().len(), 2);
        assert!(s.events().is_empty());
    }
}
