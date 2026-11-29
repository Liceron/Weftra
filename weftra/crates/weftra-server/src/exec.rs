//! Running flows: request preparation, the background run driver and the stream framers shared by
//! `/run`, `/build`, `/webhook` and `/api/v2/workflows`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use weftra_core::agui::AguiTranslator;
use weftra_core::engine::RunRequest;
use weftra_core::error::FlowError;
use weftra_core::hitl::{Checkpoint, CheckpointMode, PauseRequest, ResumeOutput, RunOutcome};
use weftra_core::events::{BuildEvent, EventSink};
use weftra_core::tweaks::Tweaks;
use weftra_core::wire::FlowData;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::error::{ApiError, ApiResult};
use crate::jobs::{EventLog, Job, JobMeta, JobStatus, Outcome};
use crate::model::Flow;
use crate::sink::{PersistContext, PersistSink, SinkOptions};
use crate::state::AppState;

/// Everything a run needs from the HTTP request (kept with a suspended job, without the request
/// variables, which are stored encrypted).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct RunInput {
    pub input_value: Option<String>,
    pub input_type: String,
    pub output_type: String,
    pub output_component: Option<String>,
    pub input_components: Vec<String>,
    pub session_id: Option<String>,
    pub tweaks: Tweaks,
    pub request_variables: HashMap<String, String>,
    pub start_component_id: Option<String>,
    pub stop_component_id: Option<String>,
    /// Chat attachments (v2 file ids or per-flow paths).
    #[serde(default)]
    pub files: Vec<String>,
    /// Per-run model override (wins over the server's `--fake-models`).
    #[serde(default)]
    pub model_override: Option<String>,
}

impl Default for RunInput {
    fn default() -> Self {
        Self {
            input_value: None,
            input_type: "chat".into(),
            output_type: "chat".into(),
            output_component: None,
            input_components: vec![],
            session_id: None,
            tweaks: Tweaks::new(),
            start_component_id: None,
            stop_component_id: None,
            request_variables: HashMap::new(),
            files: vec![],
            model_override: None,
        }
    }
}

/// Which engine entry point drives the job.
#[derive(Debug, Clone)]
pub(crate) enum ExecMode {
    /// `FlowEngine::run` (fail fast, `/run` result).
    Run,
    /// `FlowEngine::build` (editor build).
    Build,
    /// `FlowEngine::resume` from a stored checkpoint with the given decisions.
    Resume(Box<Checkpoint>, HashMap<String, Value>),
}

/// The graph to execute: an explicit override or the stored one.
pub(crate) fn flow_graph(flow: &Flow, override_data: Option<Value>) -> ApiResult<FlowData> {
    let v = override_data.filter(|v| !v.is_null()).or_else(|| flow.data.clone()).filter(|v| !v.is_null());
    let Some(v) = v else { return Err(ApiError::bad_request("the flow has no data to run")) };
    serde_json::from_value(v).map_err(|e| ApiError::bad_request(format!("invalid flow data: {e}")))
}

/// Entries kept by [`FlowCache`] (a parsed graph of a large flow takes a few MB).
const FLOW_CACHE_CAP: usize = 32;

/// Parsed graphs of stored flows by flow id. An entry is used only while the row it was parsed from is
/// current: both `version_token` (rotated on every `data` change) and `updated_at` must match the row
/// the caller loaded, so an update never serves a stale graph. Renames and deletes also forget the entry
/// (the trace name of a run comes from here); other entries age out at [`FLOW_CACHE_CAP`].
#[derive(Default)]
pub(crate) struct FlowCache {
    map: dashmap::DashMap<String, CachedFlow>,
}

struct CachedFlow {
    version_token: String,
    updated_at: String,
    name: String,
    data: Arc<FlowData>,
}

impl FlowCache {
    fn get(&self, flow: &Flow) -> Option<Arc<FlowData>> {
        let e = self.map.get(&flow.id)?;
        (e.version_token == flow.version_token && e.updated_at == flow.updated_at).then(|| e.data.clone())
    }

    fn put(&self, flow: &Flow, data: Arc<FlowData>) {
        if self.map.len() >= FLOW_CACHE_CAP && !self.map.contains_key(&flow.id) {
            let victim = self.map.iter().next().map(|e| e.key().clone());
            if let Some(k) = victim {
                self.map.remove(&k);
            }
        }
        self.map.insert(flow.id.clone(), CachedFlow { version_token: flow.version_token.clone(), updated_at: flow.updated_at.clone(), name: flow.name.clone(), data });
    }

    /// The name of the flow as of its last cached graph.
    pub(crate) fn name(&self, flow_id: &str) -> Option<String> {
        self.map.get(flow_id).map(|e| e.name.clone())
    }

    /// Drop the entry of a renamed or deleted flow.
    pub(crate) fn forget(&self, flow_id: &str) {
        self.map.remove(flow_id);
    }
}

/// The stored graph of `flow`, parsed once per flow version and shared. `flow` may be a head row without
/// `data` ([`crate::store::FlowStore::find_flow_head`]): the full row is then loaded on a cache miss.
pub(crate) async fn stored_graph(st: &AppState, flow: &Flow) -> ApiResult<Arc<FlowData>> {
    if let Some(d) = st.flow_cache.get(flow) {
        return Ok(d);
    }
    let full;
    let row = if flow.data.is_some() {
        flow
    } else {
        full = st.store.get_flow_global(&flow.id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
        &full
    };
    let data = Arc::new(flow_graph(row, None)?);
    st.flow_cache.put(row, data.clone());
    Ok(data)
}

/// HTTP status for an engine error.
pub(crate) fn status_for(e: &FlowError) -> StatusCode {
    match e {
        FlowError::Wire(_) | FlowError::Graph(_) | FlowError::InvalidEdge { .. } | FlowError::MultipleChatInputs | FlowError::VertexNotFound(_) | FlowError::Request(_) => StatusCode::BAD_REQUEST,
        FlowError::Cancelled => StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST),
        FlowError::Unsupported(_) => StatusCode::BAD_REQUEST,
        // runs pause through the resumable APIs; a nested pause (sub-flow) surfaces as a conflict
        FlowError::Paused(_) => StatusCode::CONFLICT,
        FlowError::Vertex { .. } | FlowError::IterationLimit(_) | FlowError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Request-scoped variables from `X-LANGFLOW-GLOBAL-VAR-<NAME>` / `X-NEXURA-GLOBAL-VAR-<NAME>` headers.
pub(crate) fn global_vars(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (k, v) in headers {
        let name = k.as_str();
        for prefix in ["x-langflow-global-var-", "x-nexura-global-var-"] {
            if let Some(var) = name.strip_prefix(prefix) {
                if let Ok(val) = v.to_str() {
                    out.insert(var.to_uppercase(), val.to_owned());
                }
            }
        }
    }
    out
}

/// Start the run in the background as the job owner (variables resolve from the owner's rows, messages
/// are stored as theirs). Events go to `job.log` after being persisted; the log is finished (with an
/// outcome) on every exit path, including engine errors raised before any event. Every event, including
/// the final `error`/`end` added here, passes through the sink, so log positions are stable event ids.
pub(crate) fn spawn_run(state: &AppState, job: Arc<Job>, flow_id: String, data: impl Into<Arc<FlowData>>, input: RunInput, mode: ExecMode) {
    spawn_run_with(state, job, flow_id, data, input, mode, SinkOptions::default());
}

/// The `{field display name: variable name}` map of the owner's `default_fields` (later variables win).
pub(crate) async fn default_field_map(state: &AppState, user_id: &str) -> indexmap::IndexMap<String, String> {
    let mut map = indexmap::IndexMap::new();
    for v in state.store.list_variables(user_id).await.unwrap_or_default() {
        for f in &v.default_fields {
            map.insert(f.clone(), v.name.clone());
        }
    }
    map
}

/// Fill empty visible `str` fields named in the owner's `default_fields` (request-local copy: a shared
/// graph is copied only when the owner has such defaults).
pub(crate) async fn apply_owner_defaults(state: &AppState, user_id: &str, data: &mut Arc<FlowData>) {
    let map = default_field_map(state, user_id).await;
    if !map.is_empty() {
        weftra_core::tweaks::apply_default_fields(Arc::make_mut(data), &map);
    }
}

/// [`spawn_run`] with durable job events / `output` events (v2 workflow jobs).
pub(crate) fn spawn_run_with(state: &AppState, job: Arc<Job>, flow_id: String, data: impl Into<Arc<FlowData>>, input: RunInput, mode: ExecMode, opts: SinkOptions) {
    let state = state.clone();
    let data: Arc<FlowData> = data.into();
    tokio::spawn(async move {
        job.set_status(JobStatus::InProgress);
        let mut data = data;
        let resuming = matches!(mode, ExecMode::Resume(..));
        if !resuming {
            // a resumed run continues on the stored snapshot, which already carries the defaults
            apply_owner_defaults(&state, &job.user_id, &mut data).await;
        }
        let session = input.session_id.clone().unwrap_or_else(|| flow_id.clone());
        let ctx = PersistContext { flow_id: flow_id.clone(), session_id: session.clone(), run_id: job.id.clone(), user_id: job.user_id.clone() };
        let outputs = opts.outputs;
        let mut opts = opts;
        if opts.trace.is_none() {
            let name = match state.flow_cache.name(&flow_id) {
                Some(n) => n,
                None => state.store.get_flow_global(&flow_id).await.ok().flatten().map(|f| f.name).unwrap_or_else(|| flow_id.clone()),
            };
            opts.trace = Some((name, json!({"input_value": input.input_value})));
        }
        if opts.telemetry.is_none() {
            opts.telemetry = state.telemetry.clone();
        }
        if opts.payload_limits.is_none() {
            opts.payload_limits = Some((state.config.telemetry.max_text_length, state.config.telemetry.max_items_length));
        }
        let sink = PersistSink::spawn_with(state.store.clone(), ctx, Some(job.log.clone()), opts);
        let engine = state.engine_for(&job.user_id);
        let stored_input = input.clone();
        let req = RunRequest {
            flow_id: Some(flow_id),
            input_value: input.input_value,
            input_type: input.input_type,
            output_type: input.output_type,
            output_component: input.output_component,
            input_components: input.input_components,
            session_id: Some(session),
            tweaks: input.tweaks,
            start_component_id: input.start_component_id,
            stop_component_id: input.stop_component_id,
            request_variables: input.request_variables,
            events: sink.clone(),
            cancel: job.cancel.clone(),
            run_id: Some(job.id.clone()),
            user_id: Some(job.user_id.clone()),
            files: input.files,
            model_override: input.model_override.or_else(|| state.config.model_override.clone()),
        };
        let mut outcome = Outcome::default();
        let mut engine_err: Option<FlowError> = None;
        let mut paused: Option<(Box<Checkpoint>, PauseRequest)> = None;
        let checkpoint_mode = match &mode {
            ExecMode::Build => CheckpointMode::Build,
            ExecMode::Run => CheckpointMode::Run,
            ExecMode::Resume(c, _) => c.mode(),
        };
        match mode {
            ExecMode::Run => match engine.run_resumable(&data, req).await {
                Ok(RunOutcome::Completed(r)) => outcome.response = Some(r),
                Ok(RunOutcome::Paused { checkpoint, request }) => paused = Some((checkpoint, request)),
                Err(e) => engine_err = Some(e),
            },
            ExecMode::Build => match engine.build_resumable(&data, req).await {
                Ok(RunOutcome::Completed(s)) => outcome.failed_vertices = s.failed,
                Ok(RunOutcome::Paused { checkpoint, request }) => paused = Some((checkpoint, request)),
                Err(e) => engine_err = Some(e),
            },
            ExecMode::Resume(checkpoint, decisions) => match engine.resume(&data, *checkpoint, decisions, req).await {
                Ok(RunOutcome::Completed(ResumeOutput::Run(r))) => outcome.response = Some(r),
                Ok(RunOutcome::Completed(ResumeOutput::Build(s))) => outcome.failed_vertices = s.failed,
                Ok(RunOutcome::Paused { checkpoint, request }) => paused = Some((checkpoint, request)),
                Err(e) => engine_err = Some(e),
            },
        }
        sink.flush().await;
        if let Some((checkpoint, request)) = paused {
            // the stream ends with `human_input_required` (no `end`); the job waits in the database
            match crate::hitl::suspend(&state, &job, &data, &stored_input, outputs, checkpoint_mode, &checkpoint, &request).await {
                Ok(()) => {
                    job.set_status(JobStatus::Suspended);
                    outcome.paused = Some(request);
                    job.log.finish(outcome);
                    return;
                }
                Err(e) => engine_err = Some(FlowError::Internal(format!("could not persist the paused run: {e}"))),
            }
        }
        if let Some(e) = &engine_err {
            outcome.cancelled = matches!(e, FlowError::Cancelled) || job.cancel.is_cancelled();
            outcome.error = Some((status_for(e), e.to_string()));
        }
        if !job.log.saw_end() {
            if let Some((_, msg)) = &outcome.error {
                if !job.log.saw_error() {
                    sink.send(BuildEvent::Error(json!({"error": msg, "text": msg})));
                }
            }
            sink.send(BuildEvent::End { build_duration: None });
            sink.flush().await;
        }
        let succeeded = !outcome.cancelled && outcome.error.is_none();
        job.set_status(if outcome.cancelled {
            JobStatus::Cancelled
        } else if outcome.error.is_some() {
            JobStatus::Failed
        } else {
            JobStatus::Completed
        });
        job.log.finish(outcome);
        // a finished workflow run counts toward the flow's memory-base capture thresholds
        #[cfg(feature = "builtin-components")]
        if succeeded {
            crate::kb::after_run(&state, &job.user_id, &job.flow_id, &job.session_id).await;
        }
        #[cfg(not(feature = "builtin-components"))]
        let _ = succeeded;
    });
}

/// Run to completion without keeping an event history. `meta` describes the start (kept with the job
/// when the run pauses).
pub(crate) async fn run_outcome(state: &AppState, flow: &Flow, data: impl Into<Arc<FlowData>>, input: RunInput, meta: JobMeta) -> (Outcome, Arc<Job>) {
    let session = input.session_id.clone().unwrap_or_else(|| flow.id.clone());
    let job = Job::new_unrecorded(&flow.id, &flow.user_id, &session);
    job.set_meta(|m| *m = meta);
    // cancels the run when the request future is dropped (client went away)
    let _guard = job.cancel.clone().drop_guard();
    spawn_run(state, job.clone(), flow.id.clone(), data, input, ExecMode::Run);
    job.log.wait_done().await;
    (job.log.outcome().unwrap_or_default(), job)
}

/// Run to completion and return the `/run` response. A pause answers 409 with the suspended job id and
/// the pending request (resume it through `POST /api/v2/workflows/{job_id}/resume`).
pub(crate) async fn run_to_end(state: &AppState, flow: &Flow, data: impl Into<Arc<FlowData>>, input: RunInput) -> ApiResult<weftra_core::engine::RunResponse> {
    let meta = JobMeta { mode: "run".into(), input_value: input.input_value.clone().unwrap_or_default(), ..JobMeta::default() };
    let (outcome, job) = run_outcome(state, flow, data, input, meta).await;
    if let Some(req) = &outcome.paused {
        return Err(ApiError::with_detail(StatusCode::CONFLICT, json!({"error": "Human input required", "code": "HUMAN_INPUT_REQUIRED", "job_id": job.id, "pending_request": req.to_json()})));
    }
    match (outcome.response, outcome.error) {
        (Some(r), _) => Ok(r),
        (None, Some((status, msg))) => Err(ApiError::new(status, msg)),
        (None, None) => Err(ApiError::internal("run produced no result")),
    }
}

// ---- framing -------------------------------------------------------------------------------------

/// Turns build events into wire frames for one endpoint.
pub(crate) trait Framer: Send + 'static {
    /// Frames sent before the first event.
    fn start(&mut self) -> Vec<String> {
        vec![]
    }
    /// Frames for one event.
    fn event(&mut self, ev: &BuildEvent) -> Vec<String>;
    /// Frames sent after the last event.
    fn finish(&mut self, _outcome: &Outcome) -> Vec<String> {
        vec![]
    }
}

/// Stream the log through a framer. When `cancel_on_drop` is given and the client goes away before the
/// run ended, the run is cancelled.
pub(crate) fn framed_body(log: Arc<EventLog>, from: usize, framer: impl Framer, cancel_on_drop: Option<CancellationToken>) -> Body {
    Body::from_stream(framed_stream(log, from, framer, cancel_on_drop))
}

/// [`framed_body`] preceded by already framed text (stored events of a resumed job).
pub(crate) fn prefixed_body(prefix: String, log: Arc<EventLog>, from: usize, framer: impl Framer) -> Body {
    let head = futures::stream::once(async move { Ok::<Bytes, Infallible>(Bytes::from(prefix)) });
    Body::from_stream(head.chain(framed_stream(log, from, framer, None)))
}

fn framed_stream(log: Arc<EventLog>, from: usize, mut framer: impl Framer, cancel_on_drop: Option<CancellationToken>) -> impl futures::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    async_stream::stream! {
        let mut guard = cancel_on_drop.map(CancellationToken::drop_guard);
        for f in framer.start() {
            yield Ok::<Bytes, Infallible>(Bytes::from(f));
        }
        let mut events = Box::pin(log.clone().stream(from));
        while let Some(ev) = events.next().await {
            for f in framer.event(&ev) {
                yield Ok(Bytes::from(f));
            }
        }
        let outcome = log.outcome().unwrap_or_default();
        for f in framer.finish(&outcome) {
            yield Ok(Bytes::from(f));
        }
        if let Some(g) = guard.take() {
            g.disarm();
        }
    }
}

/// A streaming response with the usual proxy-friendly headers.
pub(crate) fn stream_response(content_type: &'static str, body: Body) -> Response {
    let mut r = Response::new(body);
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

impl Framer for Box<dyn Framer> {
    fn start(&mut self) -> Vec<String> {
        (**self).start()
    }
    fn event(&mut self, ev: &BuildEvent) -> Vec<String> {
        (**self).event(ev)
    }
    fn finish(&mut self, outcome: &Outcome) -> Vec<String> {
        (**self).finish(outcome)
    }
}

/// The v1 shape of an event: `end_vertex.output_meta` keeps only its `{output name: {display_name, types}}`
/// map (the terminal-vertex keys the engine adds for the v2 `output` event are stripped).
pub(crate) fn v1_event(ev: &BuildEvent) -> std::borrow::Cow<'_, BuildEvent> {
    match ev {
        BuildEvent::EndVertex { build_data, output_meta } if output_meta.get("outputs").is_some_and(Value::is_object) => {
            std::borrow::Cow::Owned(BuildEvent::EndVertex { build_data: build_data.clone(), output_meta: output_meta["outputs"].clone() })
        }
        _ => std::borrow::Cow::Borrowed(ev),
    }
}

/// Every event as `json\n\n` (the v1 build stream).
pub(crate) struct NdjsonFramer;

impl Framer for NdjsonFramer {
    fn event(&mut self, ev: &BuildEvent) -> Vec<String> {
        vec![v1_event(ev).to_ndjson()]
    }
}

/// The reduced event set of `/run?stream=true`, ending with `end{result}`.
pub(crate) struct RunStreamFramer {
    pub session_id: String,
    pub saw_error: bool,
}

const RUN_STREAM_EVENTS: &[&str] = &["add_message", "token", "end_vertex", "error", "build_start", "build_end", "log", "remove_message", "human_input_required"];

impl Framer for RunStreamFramer {
    fn event(&mut self, ev: &BuildEvent) -> Vec<String> {
        if matches!(ev, BuildEvent::Error(_)) {
            self.saw_error = true;
        }
        if RUN_STREAM_EVENTS.contains(&ev.name()) {
            vec![v1_event(ev).to_ndjson()]
        } else {
            vec![]
        }
    }
    fn finish(&mut self, outcome: &Outcome) -> Vec<String> {
        let mut out = vec![];
        if outcome.paused.is_some() {
            // the run is suspended: no `end` frame (the client resumes through the v2 route)
            return out;
        }
        if let Some((_, msg)) = &outcome.error {
            if !self.saw_error {
                out.push(format!("{}\n\n", json!({"event": "error", "data": {"error": msg}})));
            }
        }
        let text = outcome.response.as_ref().map(|r| r.text()).unwrap_or_default();
        out.push(format!("{}\n\n", json!({"event": "end", "data": {"result": {"session_id": self.session_id, "message": text}}})));
        out
    }
}

/// SSE frames (`id:` + `data:`) of the raw build events (v2 `langflow` protocol).
pub(crate) struct SseFramer {
    pub next_id: u64,
}

impl Framer for SseFramer {
    fn event(&mut self, ev: &BuildEvent) -> Vec<String> {
        self.next_id += 1;
        vec![ev.to_sse(self.next_id)]
    }
}

/// SSE frames of AG-UI events (v2 `agui` protocol). Nothing is sent after the first terminal event.
pub(crate) struct AguiFramer {
    translator: AguiTranslator,
    next_id: u64,
    terminal: bool,
}

impl AguiFramer {
    pub fn new(run_id: &str, thread_id: &str, expose_graph_state: bool) -> Self {
        Self { translator: AguiTranslator::new(run_id, thread_id, expose_graph_state), next_id: 0, terminal: false }
    }
    fn frames(&mut self, values: Vec<Value>) -> Vec<String> {
        let mut out = vec![];
        for v in values {
            if self.terminal {
                break;
            }
            if matches!(v.get("type").and_then(Value::as_str), Some("RUN_FINISHED" | "RUN_ERROR")) {
                self.terminal = true;
            }
            self.next_id += 1;
            out.push(format!("id: {}\ndata: {}\n\n", self.next_id, v));
        }
        out
    }
}

impl Framer for AguiFramer {
    fn start(&mut self) -> Vec<String> {
        let v = self.translator.start();
        self.frames(v)
    }
    fn event(&mut self, ev: &BuildEvent) -> Vec<String> {
        // the v2 `output` event belongs to the langflow protocol only
        if matches!(ev, BuildEvent::Output(_)) {
            return vec![];
        }
        let v = self.translator.translate(ev);
        self.frames(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_var_headers_are_uppercased() {
        let mut h = HeaderMap::new();
        h.insert("x-langflow-global-var-api_key", "k".parse().unwrap());
        h.insert("x-nexura-global-var-city", "paris".parse().unwrap());
        h.insert("x-other", "z".parse().unwrap());
        let v = global_vars(&h);
        assert_eq!(v.get("API_KEY").map(String::as_str), Some("k"));
        assert_eq!(v.get("CITY").map(String::as_str), Some("paris"));
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn agui_framer_stops_after_first_terminal_frame() {
        let mut f = AguiFramer::new("r", "t", false);
        assert!(f.start()[0].contains("RUN_STARTED"));
        let a = f.event(&BuildEvent::Cancelled { reason: "x".into() });
        assert!(a.iter().any(|s| s.contains("RUN_FINISHED")));
        assert!(f.event(&BuildEvent::End { build_duration: None }).is_empty());
    }

    #[test]
    fn run_stream_filters_and_closes_with_end_result() {
        let mut f = RunStreamFramer { session_id: "s".into(), saw_error: false };
        assert!(f.event(&BuildEvent::VerticesSorted { ids: vec![], to_run: vec![] }).is_empty());
        assert!(f.event(&BuildEvent::End { build_duration: Some(1.0) }).is_empty());
        assert_eq!(f.event(&BuildEvent::BuildEnd {}).len(), 1);
        let fin = f.finish(&Outcome { error: Some((StatusCode::BAD_REQUEST, "bad".into())), ..Outcome::default() });
        assert!(fin[0].contains("\"error\"") && fin[1].contains("\"end\""));
    }
}
