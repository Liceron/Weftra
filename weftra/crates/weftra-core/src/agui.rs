//! Adapter from build events to AG-UI protocol events (spec 7.6).
//!
//! One [`AguiTranslator`] per run. Frames are JSON objects in the AG-UI wire form
//! (`{"type": "RUN_STARTED", "runId": ..., "threadId": ...}`: `type` in SCREAMING_SNAKE_CASE, fields in
//! camelCase, absent optionals omitted), ready to be sent as SSE `data:` lines.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::events::BuildEvent;

/// Content-block types without an AG-UI primitive; they ride as `CUSTOM langflow.content.<type>`.
const CUSTOM_CONTENT_TYPES: &[&str] = &["json", "code", "media", "error"];

#[derive(Debug, Default)]
struct Buffered {
    chunks: Vec<String>,
    final_text: Option<String>,
}

impl Buffered {
    fn complete(&self) -> bool {
        self.final_text.is_some()
    }
    fn text(&self) -> String {
        self.final_text.clone().unwrap_or_else(|| self.chunks.concat())
    }
}

/// Stateful translator from [`BuildEvent`]s to AG-UI events.
#[derive(Debug)]
pub struct AguiTranslator {
    run_id: String,
    thread_id: String,
    expose_graph_state: bool,
    open_message_id: Option<String>,
    buffered: IndexMap<String, Buffered>,
    emitted_text: HashSet<String>,
    started_tools: HashSet<String>,
    resulted_tools: HashSet<String>,
    emitted_content: HashMap<String, String>,
    inactivated: HashSet<String>,
}

fn ev(kind: &str, fields: Value) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!(kind));
    if let Value::Object(f) = fields {
        m.extend(f);
    }
    Value::Object(m)
}

impl AguiTranslator {
    /// A translator for one run. With `expose_graph_state = false` all `STATE_*`, `STEP_*` and
    /// `langflow.log` events are suppressed.
    pub fn new(run_id: &str, thread_id: &str, expose_graph_state: bool) -> Self {
        Self {
            run_id: run_id.into(),
            thread_id: thread_id.into(),
            expose_graph_state,
            open_message_id: None,
            buffered: IndexMap::new(),
            emitted_text: HashSet::new(),
            started_tools: HashSet::new(),
            resulted_tools: HashSet::new(),
            emitted_content: HashMap::new(),
            inactivated: HashSet::new(),
        }
    }

    /// `RUN_STARTED` plus (when exposing graph state) an empty node snapshot.
    pub fn start(&self) -> Vec<Value> {
        let mut out = vec![ev("RUN_STARTED", json!({"threadId": self.thread_id, "runId": self.run_id}))];
        if self.expose_graph_state {
            out.push(ev("STATE_SNAPSHOT", json!({"snapshot": {"nodes": {}}})));
        }
        out
    }

    fn finished(&self) -> Value {
        ev("RUN_FINISHED", json!({"threadId": self.thread_id, "runId": self.run_id}))
    }

    fn set_node(id: &str, status: &str, output: Value) -> Value {
        json!({"op": "add", "path": format!("/nodes/{id}"), "value": {"status": status, "output": output}})
    }

    /// Map one build event to zero or more AG-UI events.
    pub fn translate(&mut self, event: &BuildEvent) -> Vec<Value> {
        match event {
            BuildEvent::Token { chunk, id } => self.token(id, chunk),
            BuildEvent::VerticesSorted { ids, to_run } => {
                if !self.expose_graph_state {
                    return vec![];
                }
                let nodes = if to_run.is_empty() { ids } else { to_run };
                let snap: Map<String, Value> = nodes.iter().map(|n| (n.clone(), json!({"status": "pending", "output": null}))).collect();
                vec![ev("STATE_SNAPSHOT", json!({"snapshot": {"nodes": snap}}))]
            }
            BuildEvent::BuildStart { id } => {
                let (true, Some(id)) = (self.expose_graph_state, id) else { return vec![] };
                self.inactivated.remove(id);
                vec![ev("STEP_STARTED", json!({"stepName": id})), ev("STATE_DELTA", json!({"delta": [Self::set_node(id, "running", Value::Null)]}))]
            }
            BuildEvent::EndVertex { build_data, .. } => {
                if !self.expose_graph_state {
                    return vec![];
                }
                let id = &build_data.id;
                self.inactivated.remove(id);
                let status = if build_data.valid { "success" } else { "error" };
                let out = serde_json::to_value(&build_data.data).unwrap_or(Value::Null);
                let mut delta = vec![Self::set_node(id, status, out)];
                for inactive in &build_data.inactivated_vertices {
                    if self.inactivated.insert(inactive.clone()) {
                        delta.push(Self::set_node(inactive, "inactive", Value::Null));
                    }
                }
                vec![ev("STEP_FINISHED", json!({"stepName": id})), ev("STATE_DELTA", json!({"delta": delta}))]
            }
            BuildEvent::AddMessage(data) => self.add_message(data),
            BuildEvent::Log(data) => {
                if self.expose_graph_state {
                    vec![ev("CUSTOM", json!({"name": "langflow.log", "value": data}))]
                } else {
                    vec![]
                }
            }
            BuildEvent::Warning { message } => vec![ev("CUSTOM", json!({"name": "langflow.warning", "value": {"message": message}}))],
            BuildEvent::RemoveMessage { id } => {
                if self.buffered.shift_remove(id).is_some() {
                    self.emitted_text.insert(id.clone());
                }
                vec![ev("CUSTOM", json!({"name": "langflow.message.removed", "value": {"message_id": id}}))]
            }
            BuildEvent::HumanInputRequired(data) => vec![ev("CUSTOM", json!({"name": "langflow.human_input_required", "value": data}))],
            BuildEvent::End { .. } => {
                let mut out = self.drain();
                out.push(self.finished());
                out
            }
            BuildEvent::Error(data) => {
                let mut out = self.drain();
                let message = data.get("text").and_then(Value::as_str).or_else(|| data.get("error").and_then(Value::as_str)).unwrap_or("Unknown error");
                let mut parts = vec![message.trim().to_owned()];
                let mut code: Option<String> = None;
                for block in data.get("content_blocks").and_then(Value::as_array).into_iter().flatten() {
                    let nested = block.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
                    for content in std::iter::once(block).chain(nested.iter()) {
                        if content.get("type").and_then(Value::as_str) != Some("error") {
                            continue;
                        }
                        if let Some(sol) = content.get("solution").and_then(Value::as_str) {
                            let sol = sol.trim();
                            if !sol.is_empty() && !parts.iter().any(|p| p == sol) {
                                parts.push(sol.to_owned());
                            }
                        }
                        if code.is_none() {
                            code = content.get("code").and_then(Value::as_str).map(str::to_owned);
                        }
                    }
                }
                let mut f = json!({"message": parts.join("\n\n")});
                if let Some(c) = code {
                    f["code"] = json!(c);
                }
                out.push(ev("RUN_ERROR", f));
                out
            }
            BuildEvent::Cancelled { reason } => self.cancel(reason),
            BuildEvent::BuildEnd {} | BuildEvent::Output(_) => vec![],
        }
    }

    /// Cancellation: close text messages, a `langflow.run.cancelled` marker, then a clean `RUN_FINISHED`
    /// (AG-UI has no cancel primitive and clients read `RUN_ERROR` as a failure).
    pub fn cancel(&mut self, reason: &str) -> Vec<Value> {
        let mut out = self.drain();
        out.push(ev("CUSTOM", json!({"name": "langflow.run.cancelled", "value": {"reason": reason}})));
        out.push(self.finished());
        out
    }

    fn token(&mut self, id: &str, chunk: &str) -> Vec<Value> {
        if id.is_empty() || self.emitted_text.contains(id) {
            return vec![];
        }
        if self.open_message_id.as_deref() == Some(id) {
            return vec![ev("TEXT_MESSAGE_CONTENT", json!({"messageId": id, "delta": chunk}))];
        }
        if self.open_message_id.is_none() {
            self.open_message_id = Some(id.to_owned());
            return vec![
                ev("TEXT_MESSAGE_START", json!({"messageId": id, "role": "assistant"})),
                ev("TEXT_MESSAGE_CONTENT", json!({"messageId": id, "delta": chunk})),
            ];
        }
        let b = self.buffered.entry(id.to_owned()).or_default();
        if !b.complete() {
            b.chunks.push(chunk.to_owned());
        }
        vec![]
    }

    fn add_message(&mut self, data: &Value) -> Vec<Value> {
        if data.get("sender").and_then(Value::as_str) == Some("User") {
            return vec![];
        }
        let id = data.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        let mut out = Vec::new();
        let (mut tool_ord, mut custom_ord) = (0usize, 0usize);
        for block in data.get("content_blocks").and_then(Value::as_array).into_iter().flatten() {
            if !block.is_object() {
                continue;
            }
            let bt = block.get("type").and_then(Value::as_str);
            if bt == Some("tool_use") {
                out.extend(self.tool_use(&id, tool_ord, block));
                tool_ord += 1;
            } else if bt.is_some_and(|t| CUSTOM_CONTENT_TYPES.contains(&t)) {
                out.extend(self.custom_content(&id, block, custom_ord, block));
                custom_ord += 1;
            }
            for content in block.get("contents").and_then(Value::as_array).into_iter().flatten() {
                let ct = content.get("type").and_then(Value::as_str);
                if ct == Some("tool_use") {
                    out.extend(self.tool_use(&id, tool_ord, content));
                    tool_ord += 1;
                } else if ct.is_some_and(|t| CUSTOM_CONTENT_TYPES.contains(&t)) {
                    out.extend(self.custom_content(&id, block, custom_ord, content));
                    custom_ord += 1;
                }
            }
        }
        let partial = data.get("properties").and_then(|p| p.get("state")).and_then(Value::as_str) == Some("partial");
        if !id.is_empty() && self.open_message_id.as_deref() == Some(id.as_str()) {
            if !partial {
                out.extend(self.close_open());
            }
        } else if !id.is_empty() && self.buffered.contains_key(&id) {
            if !partial {
                let text = data.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                if let Some(b) = self.buffered.get_mut(&id) {
                    b.final_text = Some(text.unwrap_or_else(|| b.chunks.concat()));
                }
            }
        } else {
            let text = data.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() && !id.is_empty() && !partial && !self.emitted_text.contains(&id) {
                if self.open_message_id.is_none() {
                    self.emitted_text.insert(id.clone());
                    out.push(ev("TEXT_MESSAGE_START", json!({"messageId": id, "role": "assistant"})));
                    out.push(ev("TEXT_MESSAGE_CONTENT", json!({"messageId": id, "delta": text})));
                    out.push(ev("TEXT_MESSAGE_END", json!({"messageId": id})));
                } else {
                    self.buffered.insert(id.clone(), Buffered { chunks: vec![], final_text: Some(text.to_owned()) });
                }
            }
        }
        out
    }

    fn tool_use(&mut self, message_id: &str, ordinal: usize, content: &Value) -> Vec<Value> {
        let call_id = match content.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(cid) => format!("{message_id}:tool:id:{cid}"),
            None => format!("{message_id}:tool:ord:{ordinal}"),
        };
        let mut out = Vec::new();
        if self.started_tools.insert(call_id.clone()) {
            let input = content.get("tool_input").filter(|v| !v.is_null()).or_else(|| content.get("input")).cloned().unwrap_or(Value::Null);
            out.push(ev(
                "TOOL_CALL_START",
                json!({"toolCallId": call_id, "toolCallName": content.get("name").and_then(Value::as_str).unwrap_or("tool"), "parentMessageId": message_id}),
            ));
            out.push(ev("TOOL_CALL_ARGS", json!({"toolCallId": call_id, "delta": input.to_string()})));
            out.push(ev("TOOL_CALL_END", json!({"toolCallId": call_id})));
        }
        if !self.resulted_tools.contains(&call_id) {
            let result = content.get("error").filter(|v| !v.is_null()).or_else(|| content.get("output").filter(|v| !v.is_null()));
            if let Some(r) = result {
                self.resulted_tools.insert(call_id.clone());
                let text = match r {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                out.push(ev("TOOL_CALL_RESULT", json!({"messageId": message_id, "toolCallId": call_id, "content": text})));
            }
        }
        out
    }

    fn custom_content(&mut self, message_id: &str, block: &Value, ordinal: usize, content: &Value) -> Vec<Value> {
        let key = match content.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(cid) => format!("{message_id}:content:id:{cid}"),
            None => format!("{message_id}:content:ord:{ordinal}"),
        };
        let fingerprint = content.to_string();
        if self.emitted_content.get(&key) == Some(&fingerprint) {
            return vec![];
        }
        self.emitted_content.insert(key, fingerprint);
        let ty = content.get("type").and_then(Value::as_str).unwrap_or("json");
        vec![ev(
            "CUSTOM",
            json!({"name": format!("langflow.content.{ty}"), "value": {"message_id": message_id, "block_title": block.get("title"), "content": content}}),
        )]
    }

    fn close_open(&mut self) -> Vec<Value> {
        let Some(closed) = self.open_message_id.take() else { return vec![] };
        self.emitted_text.insert(closed.clone());
        let mut out = vec![ev("TEXT_MESSAGE_END", json!({"messageId": closed}))];
        out.extend(self.promote_next());
        out
    }

    fn promote_next(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while self.open_message_id.is_none() {
            let Some((id, b)) = self.buffered.shift_remove_index(0) else { break };
            if self.emitted_text.contains(&id) {
                continue;
            }
            let text = b.text();
            if b.complete() {
                self.emitted_text.insert(id.clone());
                if !text.is_empty() {
                    out.push(ev("TEXT_MESSAGE_START", json!({"messageId": id, "role": "assistant"})));
                    out.push(ev("TEXT_MESSAGE_CONTENT", json!({"messageId": id, "delta": text})));
                    out.push(ev("TEXT_MESSAGE_END", json!({"messageId": id})));
                }
                continue;
            }
            self.open_message_id = Some(id.clone());
            out.push(ev("TEXT_MESSAGE_START", json!({"messageId": id, "role": "assistant"})));
            if !text.is_empty() {
                out.push(ev("TEXT_MESSAGE_CONTENT", json!({"messageId": id, "delta": text})));
            }
        }
        out
    }

    fn drain(&mut self) -> Vec<Value> {
        let mut out = self.close_open();
        while self.open_message_id.is_some() {
            out.extend(self.close_open());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{ResultDataResponse, VertexBuildResponse};

    fn types(v: &[Value]) -> Vec<String> {
        v.iter().map(|e| e["type"].as_str().unwrap().to_owned()).collect()
    }

    fn end_vertex(id: &str, valid: bool, inactive: &[&str]) -> BuildEvent {
        BuildEvent::EndVertex {
            build_data: Box::new(VertexBuildResponse {
                id: id.into(),
                valid,
                params: String::new(),
                inactivated_vertices: inactive.iter().map(|s| (*s).to_owned()).collect(),
                next_vertices_ids: vec![],
                top_level_vertices: vec![],
                timestamp: String::new(),
                data: ResultDataResponse::default(),
            }),
            output_meta: json!({}),
        }
    }

    #[test]
    fn run_lifecycle_and_graph_state() {
        let mut t = AguiTranslator::new("run1", "thread1", true);
        let s = t.start();
        assert_eq!(types(&s), ["RUN_STARTED", "STATE_SNAPSHOT"]);
        assert_eq!(s[0]["runId"], "run1");
        assert_eq!(s[0]["threadId"], "thread1");
        let e = t.translate(&BuildEvent::VerticesSorted { ids: vec!["a".into()], to_run: vec!["a".into(), "b".into()] });
        assert_eq!(e[0]["snapshot"]["nodes"]["b"]["status"], "pending");
        let e = t.translate(&BuildEvent::BuildStart { id: Some("a".into()) });
        assert_eq!(types(&e), ["STEP_STARTED", "STATE_DELTA"]);
        assert_eq!(e[1]["delta"][0]["path"], "/nodes/a");
        assert_eq!(e[1]["delta"][0]["value"]["status"], "running");
        assert!(t.translate(&BuildEvent::BuildStart { id: None }).is_empty());
        let e = t.translate(&end_vertex("a", true, &["b"]));
        assert_eq!(types(&e), ["STEP_FINISHED", "STATE_DELTA"]);
        assert_eq!(e[1]["delta"][0]["value"]["status"], "success");
        assert_eq!(e[1]["delta"][1]["value"]["status"], "inactive");
        // inactive is reported once
        let e = t.translate(&end_vertex("c", false, &["b"]));
        assert_eq!(e[1]["delta"].as_array().unwrap().len(), 1);
        assert_eq!(e[1]["delta"][0]["value"]["status"], "error");
        let e = t.translate(&BuildEvent::End { build_duration: Some(1.0) });
        assert_eq!(types(&e), ["RUN_FINISHED"]);
    }

    #[test]
    fn graph_state_can_be_suppressed() {
        let mut t = AguiTranslator::new("r", "t", false);
        assert_eq!(types(&t.start()), ["RUN_STARTED"]);
        assert!(t.translate(&BuildEvent::BuildStart { id: Some("a".into()) }).is_empty());
        assert!(t.translate(&end_vertex("a", true, &[])).is_empty());
        assert!(t.translate(&BuildEvent::Log(json!({"x": 1}))).is_empty());
    }

    #[test]
    fn tokens_open_one_message_and_buffer_parallel_ones() {
        let mut t = AguiTranslator::new("r", "t", true);
        let e = t.translate(&BuildEvent::Token { chunk: "He".into(), id: "m1".into() });
        assert_eq!(types(&e), ["TEXT_MESSAGE_START", "TEXT_MESSAGE_CONTENT"]);
        let e = t.translate(&BuildEvent::Token { chunk: "llo".into(), id: "m1".into() });
        assert_eq!(types(&e), ["TEXT_MESSAGE_CONTENT"]);
        // another message streams in parallel: buffered
        assert!(t.translate(&BuildEvent::Token { chunk: "B".into(), id: "m2".into() }).is_empty());
        // a partial add_message does not close
        assert!(t.translate(&BuildEvent::AddMessage(json!({"id": "m1", "text": "He", "sender": "Machine", "properties": {"state": "partial"}}))).is_empty());
        // finalizer closes m1 and promotes m2 (still streaming: START + buffered content)
        let e = t.translate(&BuildEvent::AddMessage(json!({"id": "m1", "text": "Hello", "sender": "Machine", "properties": {"state": "complete"}})));
        assert_eq!(types(&e), ["TEXT_MESSAGE_END", "TEXT_MESSAGE_START", "TEXT_MESSAGE_CONTENT"]);
        assert_eq!(e[2]["delta"], "B");
        // a token for an already ended message is dropped
        assert!(t.translate(&BuildEvent::Token { chunk: "x".into(), id: "m1".into() }).is_empty());
        // run end drains the open message
        let e = t.translate(&BuildEvent::End { build_duration: None });
        assert_eq!(types(&e), ["TEXT_MESSAGE_END", "RUN_FINISHED"]);
    }

    #[test]
    fn add_message_without_tokens_emits_full_trio_and_skips_user_messages() {
        let mut t = AguiTranslator::new("r", "t", true);
        assert!(t.translate(&BuildEvent::AddMessage(json!({"id": "u", "text": "hi", "sender": "User"}))).is_empty());
        let e = t.translate(&BuildEvent::AddMessage(json!({"id": "m", "text": "yo", "sender": "Machine"})));
        assert_eq!(types(&e), ["TEXT_MESSAGE_START", "TEXT_MESSAGE_CONTENT", "TEXT_MESSAGE_END"]);
        // re-fired message is not emitted twice
        assert!(t.translate(&BuildEvent::AddMessage(json!({"id": "m", "text": "yo", "sender": "Machine"}))).is_empty());
    }

    #[test]
    fn tool_use_blocks_and_custom_content_are_deduplicated() {
        let mut t = AguiTranslator::new("r", "t", true);
        let msg = json!({"id": "m", "text": "", "sender": "Machine", "content_blocks": [
            {"title": "Agent Steps", "contents": [
                {"type": "tool_use", "name": "calc", "tool_input": {"a": 1}, "output": "2"},
                {"type": "json", "data": {"k": 1}}]}]});
        let e = t.translate(&BuildEvent::AddMessage(msg.clone()));
        assert_eq!(types(&e), ["TOOL_CALL_START", "TOOL_CALL_ARGS", "TOOL_CALL_END", "TOOL_CALL_RESULT", "CUSTOM"]);
        assert_eq!(e[0]["toolCallName"], "calc");
        assert_eq!(e[1]["delta"], "{\"a\":1}");
        assert_eq!(e[3]["content"], "2");
        assert_eq!(e[4]["name"], "langflow.content.json");
        assert!(t.translate(&BuildEvent::AddMessage(msg)).is_empty());
    }

    #[test]
    fn errors_cancel_and_misc_events() {
        let mut t = AguiTranslator::new("r", "t", true);
        t.translate(&BuildEvent::Token { chunk: "a".into(), id: "m".into() });
        let e = t.translate(&BuildEvent::Error(json!({"text": " boom ", "content_blocks": [{"type": "error", "solution": "retry", "code": "E1"}]})));
        assert_eq!(types(&e), ["TEXT_MESSAGE_END", "RUN_ERROR"]);
        assert_eq!(e[1]["message"], "boom\n\nretry");
        assert_eq!(e[1]["code"], "E1");
        let e = t.translate(&BuildEvent::Error(json!({"error": "plain"})));
        assert_eq!(e[0]["message"], "plain");
        let e = t.translate(&BuildEvent::Cancelled { reason: "stop".into() });
        assert_eq!(types(&e), ["CUSTOM", "RUN_FINISHED"]);
        assert_eq!(e[0]["name"], "langflow.run.cancelled");
        let e = t.translate(&BuildEvent::Warning { message: "w".into() });
        assert_eq!(e[0]["name"], "langflow.warning");
        let e = t.translate(&BuildEvent::RemoveMessage { id: "x".into() });
        assert_eq!(e[0]["name"], "langflow.message.removed");
        let e = t.translate(&BuildEvent::HumanInputRequired(json!({})));
        assert_eq!(e[0]["name"], "langflow.human_input_required");
    }
}
