//! The persistence hook: an [`EventSink`] that stores chat messages, vertex builds, transactions and the
//! run's trace while a run executes, then forwards each event downstream.
//!
//! Messages and durable job events are written before the event is forwarded, so a client that has seen
//! an event can already read them back (memory components and resumed jobs rely on that). Vertex builds,
//! transactions, spans and trace rows are telemetry: with a [`TelemetryWriter`] (the server's default)
//! they are queued and stored in batches by its background task, and readers flush it first
//! ([`TelemetryWriter::flush`]); without one they are written as the events arrive. Their payloads are
//! bounded by [`SinkOptions::payload_limits`] (Langflow's `max_text_length` / `max_items_length`).

use std::sync::Arc;

use weftra_core::events::{BuildEvent, EventSink};
use weftra_core::value::LfMessage;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::model::{Message, TransactionRow, VertexBuildRow};
use crate::store::FlowStore;
use crate::telemetry::{bound_result_data, bound_str, TelemetryRow, TelemetryWriter};

enum Cmd {
    Event(BuildEvent),
    Flush(oneshot::Sender<()>),
}

/// Who the stored rows belong to.
#[derive(Debug, Clone)]
pub struct PersistContext {
    /// Flow id.
    pub flow_id: String,
    /// Default session for messages without one.
    pub session_id: String,
    /// Run or job id.
    pub run_id: String,
    /// Owner of the stored messages (the flow owner).
    pub user_id: String,
}

/// Extra work of the sink for durable v2 workflow jobs.
#[derive(Debug, Clone, Default)]
pub struct SinkOptions {
    /// Store durable events in `job_event` under the run id, numbered like the live SSE ids.
    pub job_events: bool,
    /// Emit the v2 `output` event after the `end_vertex` of terminal vertices: `Some(false)` for output
    /// components only, `Some(true)` for every terminal vertex (`expose_graph_state`), `None` for none.
    pub outputs: Option<bool>,
    /// Also publish every event here (live `webhook-events` subscribers); a full subscriber lags and
    /// loses events rather than slowing the run.
    pub tap: Option<tokio::sync::broadcast::Sender<BuildEvent>>,
    /// Number of events stored before this sink started (resumed jobs continue their numbering).
    pub seq_start: i64,
    /// Record a trace (one per run id) with one span per vertex build: `(trace name, input)`.
    pub trace: Option<(String, Value)>,
    /// Queue vertex builds, transactions, spans and trace rows here instead of writing them directly.
    pub telemetry: Option<TelemetryWriter>,
    /// `(max_text_length, max_items_length)` of stored build data, transactions and spans (`None`: unbounded).
    pub payload_limits: Option<(usize, usize)>,
}

/// Where telemetry rows go: the writer's queue, or straight to the store.
struct Telemetry<'a> {
    store: &'a dyn FlowStore,
    writer: Option<&'a TelemetryWriter>,
}

impl Telemetry<'_> {
    async fn put(&self, row: TelemetryRow) {
        if let Some(w) = self.writer {
            w.enqueue(row);
            return;
        }
        let (what, res) = match &row {
            TelemetryRow::Transaction(t) => ("transaction", self.store.add_transaction(t.clone()).await),
            TelemetryRow::VertexBuild(b) => ("vertex build", self.store.add_vertex_build(b.clone()).await),
            TelemetryRow::Span(s) => ("span", self.store.add_span(s).await),
            TelemetryRow::Trace(t) => ("trace", self.store.upsert_trace(t).await),
        };
        if let Err(e) = res {
            tracing::warn!("could not store {what}: {e}");
        }
    }
}

/// `llm` / `tool` / `retriever` / `embedding` / `parser` / `chain` from a vertex id (`OpenAIModel-x1`).
pub fn span_type(vertex_id: &str) -> &'static str {
    let key = vertex_id.split('-').next().unwrap_or(vertex_id).to_ascii_lowercase();
    if key.contains("embedding") {
        "embedding"
    } else if key.contains("model") || key.contains("llm") || key.contains("agent") {
        "llm"
    } else if key.contains("tool") || key.contains("search") || key.contains("api") {
        "tool"
    } else if key.contains("retriever") || key.contains("knowledge") || key.contains("vectorstore") || key.contains("memory") {
        "retriever"
    } else if key.contains("parse") || key.contains("parser") {
        "parser"
    } else {
        "chain"
    }
}

/// Per-run trace bookkeeping of the writer task.
struct TraceState {
    started: std::time::Instant,
    last_ai_text: Option<String>,
    tokens: i64,
    failed: bool,
}

fn now_rfc() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn trace_event(out: &Telemetry<'_>, ctx: &PersistContext, ts: &mut TraceState, ev: &BuildEvent, end_data: Option<&Value>) {
    match ev {
        BuildEvent::AddMessage(d) => {
            if d.get("sender").and_then(Value::as_str) == Some("Machine") {
                if let Some(t) = d.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    ts.last_ai_text = Some(t.to_owned());
                }
            }
        }
        BuildEvent::EndVertex { build_data, .. } => {
            let data = end_data.unwrap_or(&Value::Null);
            let ms = data.get("timedelta").and_then(Value::as_f64).map(|s| (s * 1000.0).round() as i64).unwrap_or(0);
            let usage = data.get("token_usage").cloned().filter(|u| !u.is_null());
            if let Some(n) = usage.as_ref().and_then(|u| u.get("total_tokens")).and_then(Value::as_i64) {
                ts.tokens += n;
            }
            if !build_data.valid {
                ts.failed = true;
            }
            let end = chrono::Utc::now();
            let start = end - chrono::Duration::milliseconds(ms);
            let name = data.get("component_display_name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(|n| format!("{n} ({})", build_data.id)).unwrap_or_else(|| build_data.id.clone());
            let span = crate::model::SpanRow {
                id: uuid::Uuid::new_v4().to_string(),
                trace_id: ctx.run_id.clone(),
                parent_span_id: None,
                name,
                span_type: span_type(&build_data.id).into(),
                status: if build_data.valid { "ok".into() } else { "error".into() },
                start_time: start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                end_time: Some(end.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                latency_ms: ms,
                inputs: None,
                outputs: data.get("outputs").cloned(),
                error: (!build_data.valid).then(|| build_data.params.clone()),
                span_kind: "internal".into(),
                attributes: serde_json::json!({"vertex_id": build_data.id, "token_usage": usage}),
            };
            out.put(TelemetryRow::Span(span)).await;
        }
        BuildEvent::Error(_) => ts.failed = true,
        _ => {}
    }
    if matches!(ev, BuildEvent::End { .. }) {
        let row = crate::model::TraceRow {
            id: ctx.run_id.clone(),
            flow_id: ctx.flow_id.clone(),
            session_id: ctx.session_id.clone(),
            name: String::new(),
            status: if ts.failed { "error".into() } else { "ok".into() },
            start_time: now_rfc(),
            end_time: Some(now_rfc()),
            total_latency_ms: ts.started.elapsed().as_millis() as i64,
            total_tokens: ts.tokens,
            user_id: ctx.user_id.clone(),
            input: None,
            output: ts.last_ai_text.as_ref().map(|t| serde_json::json!({"text": t})),
        };
        out.put(TelemetryRow::Trace(row)).await;
    }
}

/// Event types kept in `job_event` (`token` is live-only), as in Langflow's langflow adapter.
pub const DURABLE_EVENTS: &[&str] = &["build_start", "build_end", "vertices_sorted", "end_vertex", "output", "add_message", "remove_message", "error", "warning", "end", "human_input_required"];

/// Event sink that persists and forwards. Create with [`PersistSink::spawn`].
pub struct PersistSink {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl PersistSink {
    /// Start the writer task. Events reach `downstream` in order, after being stored.
    pub fn spawn(store: Arc<dyn FlowStore>, ctx: PersistContext, downstream: Option<Arc<dyn EventSink>>) -> Arc<Self> {
        Self::spawn_with(store, ctx, downstream, SinkOptions::default())
    }

    /// [`PersistSink::spawn`] with durable job events and `output` events. Event number `n` (1-based, in
    /// forwarding order) is the `seq` stored in `job_event` and the SSE id of the live stream.
    pub fn spawn_with(store: Arc<dyn FlowStore>, ctx: PersistContext, downstream: Option<Arc<dyn EventSink>>, opts: SinkOptions) -> Arc<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
        tokio::spawn(async move {
            let out = Telemetry { store: store.as_ref(), writer: opts.telemetry.as_ref() };
            let (max_len, max_items) = match opts.payload_limits {
                Some((l, i)) => (Some(l), Some(i)),
                None => (None, None),
            };
            let mut seq: i64 = opts.seq_start;
            let mut trace = match &opts.trace {
                Some((name, input)) => {
                    let row = crate::model::TraceRow {
                        id: ctx.run_id.clone(),
                        flow_id: ctx.flow_id.clone(),
                        session_id: ctx.session_id.clone(),
                        name: name.clone(),
                        status: "unset".into(),
                        start_time: now_rfc(),
                        end_time: None,
                        total_latency_ms: 0,
                        total_tokens: 0,
                        user_id: ctx.user_id.clone(),
                        input: Some(input.clone()),
                        output: None,
                    };
                    out.put(TelemetryRow::Trace(row)).await;
                    Some(TraceState { started: std::time::Instant::now(), last_ai_text: None, tokens: 0, failed: false })
                }
                None => None,
            };
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    Cmd::Event(ev) => {
                        let extra = match (&ev, opts.outputs) {
                            (BuildEvent::EndVertex { output_meta, .. }, Some(all)) if all || output_meta.get("is_output").and_then(serde_json::Value::as_bool) == Some(true) => {
                                weftra_core::events::terminal_output(&ev)
                            }
                            _ => None,
                        };
                        for ev in std::iter::once(ev).chain(extra) {
                            seq += 1;
                            // the bounded JSON of a vertex result, built once for the build, transaction and span rows
                            let end_data = match &ev {
                                BuildEvent::EndVertex { build_data, .. } => Some(bound_result_data(&build_data.data, max_len, max_items)),
                                _ => None,
                            };
                            persist_event(&out, &ctx, &ev, end_data.as_ref(), max_len).await;
                            if let Some(ts) = trace.as_mut() {
                                trace_event(&out, &ctx, ts, &ev, end_data.as_ref()).await;
                            }
                            if opts.job_events && DURABLE_EVENTS.contains(&ev.name()) {
                                if let Err(e) = store.add_job_event(&ctx.run_id, seq, ev.name(), &ev.to_value()).await {
                                    tracing::warn!("could not store job event: {e}");
                                }
                            }
                            if let Some(t) = &opts.tap {
                                let _ = t.send(ev.clone());
                            }
                            if let Some(d) = &downstream {
                                d.send(ev);
                            }
                        }
                    }
                    Cmd::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        Arc::new(Self { tx })
    }

    /// Wait until every event sent so far was stored and forwarded.
    pub async fn flush(&self) {
        let (ack, wait) = oneshot::channel();
        if self.tx.send(Cmd::Flush(ack)).is_ok() {
            let _ = wait.await;
        }
    }
}

impl EventSink for PersistSink {
    fn send(&self, event: BuildEvent) {
        let _ = self.tx.send(Cmd::Event(event));
    }
}

/// Convert an `add_message` payload to a stored row. Messages without an id cannot be upserted and are skipped.
pub fn message_row(data: &Value, ctx: &PersistContext) -> Option<Message> {
    let m: LfMessage = serde_json::from_value(data.clone()).ok()?;
    let id = m.id.clone()?;
    Some(Message {
        id,
        flow_id: m.flow_id.clone().or_else(|| Some(ctx.flow_id.clone())),
        run_id: Some(ctx.run_id.clone()),
        session_id: m.session_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| ctx.session_id.clone()),
        sender: m.sender.clone().unwrap_or_else(|| "Machine".into()),
        sender_name: m.sender_name.clone().unwrap_or_else(|| "AI".into()),
        text: m.text,
        files: m.files,
        error: m.error,
        edit: m.edit,
        properties: m.properties,
        category: m.category,
        content_blocks: m.content_blocks,
        timestamp: m.timestamp.unwrap_or_else(weftra_core::util::now_iso),
        user_id: Some(ctx.user_id.clone()),
    })
}

async fn persist_event(out: &Telemetry<'_>, ctx: &PersistContext, ev: &BuildEvent, end_data: Option<&Value>, max_len: Option<usize>) {
    let store = out.store;
    match ev {
        BuildEvent::AddMessage(data) => {
            if let Some(row) = message_row(data, ctx) {
                if let Err(e) = store.upsert_message(&row).await {
                    tracing::warn!("could not store message: {e}");
                }
            }
        }
        BuildEvent::RemoveMessage { id } => {
            if let Err(e) = store.delete_messages(&ctx.user_id, std::slice::from_ref(id)).await {
                tracing::warn!("could not remove message: {e}");
            }
        }
        BuildEvent::EndVertex { build_data, .. } => {
            let data = end_data.cloned().unwrap_or(Value::Null);
            let ts = weftra_core::util::now_iso();
            let tx = TransactionRow {
                id: uuid::Uuid::new_v4().to_string(),
                timestamp: ts.clone(),
                vertex_id: build_data.id.clone(),
                target_id: build_data.next_vertices_ids.first().cloned(),
                inputs: None,
                outputs: data.get("outputs").cloned(),
                status: if build_data.valid { "success".into() } else { "error".into() },
                error: (!build_data.valid).then(|| build_data.params.clone()),
                flow_id: ctx.flow_id.clone(),
                session_id: Some(ctx.session_id.clone()),
            };
            let row = VertexBuildRow {
                build_id: uuid::Uuid::new_v4().to_string(),
                flow_id: ctx.flow_id.clone(),
                id: build_data.id.clone(),
                job_id: Some(ctx.run_id.clone()),
                timestamp: ts,
                valid: build_data.valid,
                params: Some(bound_str(&build_data.params, max_len)),
                artifacts: data.get("artifacts").cloned(),
                data: Some(data),
            };
            out.put(TelemetryRow::VertexBuild(row)).await;
            out.put(TelemetryRow::Transaction(tx)).await;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx() -> PersistContext {
        PersistContext { flow_id: "f1".into(), session_id: "s1".into(), run_id: "r1".into(), user_id: "u1".into() }
    }

    #[test]
    fn message_rows_fill_defaults_and_need_an_id() {
        let row = message_row(&json!({"id": "m", "text": "hi", "sender": "User", "sender_name": "Me", "properties": {"state": "complete"}}), &ctx()).unwrap();
        assert_eq!((row.flow_id.as_deref(), row.session_id.as_str(), row.sender.as_str()), (Some("f1"), "s1", "User"));
        assert_eq!(row.properties["state"], "complete");
        assert_eq!(row.user_id.as_deref(), Some("u1"));
        let anon = message_row(&json!({"id": "m", "text": "x"}), &ctx()).unwrap();
        assert_eq!((anon.sender.as_str(), anon.sender_name.as_str()), ("Machine", "AI"));
        assert!(message_row(&json!({"text": "no id"}), &ctx()).is_none());
        let own = message_row(&json!({"id": "m", "text": "x", "session_id": "other", "flow_id": "f9"}), &ctx()).unwrap();
        assert_eq!((own.session_id.as_str(), own.flow_id.as_deref()), ("other", Some("f9")));
    }
}
