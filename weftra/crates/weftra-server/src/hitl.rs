//! Human-in-the-loop on the server (spec 10, 2.11): persisting a paused run, the pending-request card
//! message, listing pending requests and resuming from the stored checkpoint.
//!
//! A run that pauses (any entry point: v2 sync / stream / background, `/run`, `/build`, webhooks, MCP)
//! becomes a durable `suspended` job row carrying the engine checkpoint, a snapshot of the graph that
//! ran, the run inputs and the request variables (encrypted with the server key). The request is also
//! stored as a chat message (`category = "human_input"`) so a reloaded playground renders the card.
//! `POST /api/v2/workflows/{job_id}/resume` validates the decision, applies the lazy timeout, claims the
//! job atomically (single use) and continues the run in the background on the same job id and event
//! numbering. Suspended jobs survive restarts and expire after `suspended_job_ttl_secs`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::StatusCode;
use weftra_core::hitl::{reroute_decision_on_timeout, Checkpoint, CheckpointMode, PauseRequest};
use weftra_core::wire::FlowData;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{ApiError, ApiResult};
use crate::exec::{self, ExecMode, RunInput};
use crate::jobs::{Job, JobKind, JobMeta};
use crate::model::{JobRow, Message};
use crate::sink::SinkOptions;
use crate::state::AppState;

/// What a resume needs besides the checkpoint (`job.resume_state`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ResumeState {
    /// `build` for editor builds, `workflow` otherwise.
    pub job_kind: String,
    /// The graph that ran (defaults applied, request overrides included).
    pub graph: Value,
    /// Run inputs without the request variables.
    pub input: RunInput,
    /// Request variables (the whole state is stored encrypted).
    #[serde(default)]
    pub variables: HashMap<String, String>,
    /// `SinkOptions::outputs` of the run.
    #[serde(default)]
    pub outputs: Option<bool>,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The card content blocks of a pause (Langflow's `HumanInputContent` inside one content block).
pub(crate) fn card_blocks(request: &PauseRequest, job_id: &str) -> Vec<Value> {
    vec![json!({
        "title": "Human input required",
        "contents": [{
            "type": "human_input",
            "request_id": request.request_id,
            "job_id": job_id,
            "kind": request.kind,
            "prompt": request.prompt,
            "options": request.options,
            "fields": [],
            "allowed_decisions": request.allowed_decisions,
            "timeout_seconds": request.timeout_seconds,
            "fallback_action": request.fallback_action,
        }],
    })]
}

/// Persist a paused run: create the job row when the run had none, store the card message, the
/// checkpoint and the resume state, and mark the job `suspended`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn suspend(st: &AppState, job: &Arc<Job>, data: &FlowData, input: &RunInput, outputs: Option<bool>, mode: CheckpointMode, checkpoint: &Checkpoint, request: &PauseRequest) -> Result<(), String> {
    let meta = job.meta();
    let existing = st.store.get_job(&job.user_id, &job.id).await.map_err(|e| e.to_string())?;
    let mut metadata = match existing.as_ref().and_then(|r| r.job_metadata.clone()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    if existing.is_none() {
        let row = JobRow {
            job_id: job.id.clone(),
            flow_id: job.flow_id.clone(),
            user_id: job.user_id.clone(),
            status: "in_progress".into(),
            kind: "workflow".into(),
            created_timestamp: job.created.clone(),
            finished_timestamp: None,
            dedupe_key: None,
            job_metadata: None,
            result: None,
            error: None,
            checkpoint: None,
            resume_state: None,
        };
        st.store.create_job(&row).await.map_err(|e| e.to_string())?;
    }
    let card = Message {
        id: uuid::Uuid::new_v4().to_string(),
        flow_id: Some(job.flow_id.clone()),
        run_id: Some(job.id.clone()),
        session_id: job.session_id.clone(),
        sender: "Machine".into(),
        sender_name: "AI".into(),
        text: String::new(),
        files: vec![],
        error: false,
        edit: false,
        properties: Map::new(),
        category: Some("human_input".into()),
        content_blocks: card_blocks(request, &job.id),
        timestamp: weftra_core::util::now_iso(),
        user_id: Some(job.user_id.clone()),
    };
    st.store.upsert_message(&card).await.map_err(|e| e.to_string())?;
    metadata.insert("session_id".into(), json!(job.session_id));
    metadata.insert("mode".into(), json!(meta.mode));
    metadata.insert("only".into(), json!(meta.only));
    metadata.insert("input_value".into(), json!(meta.input_value));
    metadata.insert("pending_request".into(), request.to_json());
    metadata.insert("card_message_id".into(), json!(card.id));
    metadata.insert("suspended_at".into(), json!(now()));
    let mut stored = input.clone();
    let variables = std::mem::take(&mut stored.request_variables);
    let state = ResumeState {
        job_kind: if job.kind == JobKind::Build || mode == CheckpointMode::Build { "build".into() } else { "workflow".into() },
        graph: serde_json::to_value(data).map_err(|e| e.to_string())?,
        input: stored,
        variables,
        outputs,
    };
    // tweaks and request variables may hold credentials: the whole state is encrypted at rest
    let plain = serde_json::to_string(&state).map_err(|e| e.to_string())?;
    let state = json!({"enc": st.crypto.encrypt(&plain).map_err(|e| e.to_string())?});
    st.store.suspend_job(&job.id, &Value::Object(metadata), &checkpoint.to_json(), &state).await.map_err(|e| e.to_string())?;
    job.set_meta(|m| m.durable = true);
    Ok(())
}

/// Expire suspended jobs paused longer than the configured TTL (lazy; also run at startup).
pub(crate) async fn expire(st: &AppState) {
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(st.config.suspended_job_ttl_secs.max(0));
    let cutoff = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match st.store.expire_suspended_jobs(&cutoff).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("{n} suspended jobs expired (timed_out)"),
        Err(e) => tracing::warn!("could not expire suspended jobs: {e}"),
    }
}

/// The pending request stored with a suspended job.
pub(crate) fn pending_request(row: &JobRow) -> Option<PauseRequest> {
    row.job_metadata.as_ref().and_then(|m| m.get("pending_request")).and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn meta_str<'a>(row: &'a JobRow, key: &str) -> Option<&'a str> {
    row.job_metadata.as_ref().and_then(|m| m.get(key)).and_then(Value::as_str)
}

/// `GET /api/v2/workflows/pending?flow_id=` rows of the caller.
pub(crate) async fn pending(st: &AppState, user_id: &str, flow_id: Option<&str>) -> ApiResult<Vec<Value>> {
    expire(st).await;
    let rows = st.store.list_suspended_jobs(user_id, flow_id).await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let req = pending_request(row)?;
            Some(json!({
                "job_id": row.job_id, "flow_id": row.flow_id, "session_id": meta_str(row, "session_id"), "created_at": row.created_timestamp,
                "request_id": req.request_id, "kind": req.kind, "prompt": req.prompt, "options": req.options, "allowed_decisions": req.allowed_decisions,
                "timeout_seconds": req.timeout_seconds, "fallback_action": req.fallback_action, "paused_at": req.paused_at,
            }))
        })
        .collect())
}

/// Set `key = value` on the human-input content of the card (only the content whose `request_id`
/// matches when given; only open contents when `only_open`).
pub(crate) fn stamp_blocks(blocks: &mut [Value], request_id: Option<&str>, key: &str, value: Value, only_open: bool) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        let Some(contents) = block.get_mut("contents").and_then(Value::as_array_mut) else { continue };
        for c in contents.iter_mut() {
            if c.get("type").and_then(Value::as_str) != Some("human_input") {
                continue;
            }
            if request_id.is_some_and(|r| c.get("request_id").and_then(Value::as_str) != Some(r)) {
                continue;
            }
            if only_open && c.get("submitted_action").is_some_and(|v| !v.is_null()) {
                continue;
            }
            c[key] = value.clone();
            changed = true;
        }
    }
    changed
}

async fn stamp_card(st: &AppState, user_id: &str, card_id: Option<&str>, request_id: Option<&str>, key: &str, value: Value, only_open: bool) {
    let Some(card_id) = card_id else { return };
    match st.store.get_message(user_id, card_id).await {
        Ok(Some(mut m)) => {
            if stamp_blocks(&mut m.content_blocks, request_id, key, value, only_open) {
                if let Err(e) = st.store.upsert_message(&m).await {
                    tracing::warn!("could not update the human-input card: {e}");
                }
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("could not read the human-input card: {e}"),
    }
}

/// Body of `POST /api/v2/workflows/{job_id}/resume`.
#[derive(Debug, Deserialize)]
pub(crate) struct ResumeBody {
    pub request_id: String,
    #[serde(default)]
    pub decision: Option<Value>,
}

fn job_error(status: StatusCode, error: &str, code: &str, message: &str, job_id: &str) -> ApiError {
    ApiError::with_detail(status, json!({"error": error, "code": code, "message": message, "job_id": job_id}))
}

/// Resume the caller's suspended job with a decision; the run continues in the background.
pub(crate) async fn resume(st: &AppState, user_id: &str, job_id: &str, body: ResumeBody) -> ApiResult<Value> {
    expire(st).await;
    let not_found = || ApiError::with_detail(StatusCode::NOT_FOUND, json!({"error": "Workflow job not found", "code": "JOB_NOT_FOUND", "job_id": job_id}));
    let row = st.store.get_job(user_id, job_id).await?.ok_or_else(not_found)?;
    let not_resumable = || job_error(StatusCode::CONFLICT, "Job is not resumable", "NOT_RESUMABLE", "Job is not suspended, already resumed, or the request_id is stale.", job_id);
    if row.status != "suspended" {
        return Err(not_resumable());
    }
    let pending = pending_request(&row).ok_or_else(not_resumable)?;
    if pending.request_id != body.request_id {
        return Err(not_resumable());
    }
    // the decision must be one of the offered ones (checked before the timeout reroute, whose
    // `__expired__` is never offered)
    let decision = match body.decision {
        Some(Value::Null) | None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => return Err(ApiError::unprocessable("decision must be an object")),
    };
    if !pending.allowed_decisions.is_empty() {
        let action = decision.get("action_id").and_then(Value::as_str);
        if !action.is_some_and(|a| pending.allowed_decisions.iter().any(|d| d == a)) {
            return Err(job_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid decision", "INVALID_DECISION", "decision.action_id is not one of the pending request's allowed_decisions.", job_id));
        }
    }
    let decision = reroute_decision_on_timeout(&pending, Some(Value::Object(decision))).unwrap_or_else(|| json!({}));
    // resuming runs the rest of the flow: the caller must still own it
    st.store.get_flow(user_id, &row.flow_id).await?.ok_or_else(not_found)?;
    let checkpoint = row.checkpoint.as_ref().ok_or_else(not_resumable).and_then(|c| Checkpoint::from_json(c).map_err(|e| ApiError::internal(format!("stored checkpoint is unreadable: {e}"))))?;
    let enc = row.resume_state.as_ref().and_then(|v| v.get("enc")).and_then(Value::as_str).ok_or_else(not_resumable)?;
    let plain = st.crypto.decrypt(enc).map_err(|_| ApiError::internal("the stored resume state could not be decrypted"))?;
    let state: ResumeState = serde_json::from_str(&plain).map_err(|e| ApiError::internal(format!("stored resume state is unreadable: {e}")))?;
    let data: FlowData = serde_json::from_value(state.graph.clone()).map_err(|e| ApiError::internal(format!("stored graph is unreadable: {e}")))?;
    let mut input = state.input.clone();
    input.request_variables = state.variables.clone();
    let seq_base = st.store.max_job_event_seq(job_id).await?;
    // single use: a concurrent or repeated resume loses here
    if !st.store.claim_suspended_job(user_id, job_id, &body.request_id).await? {
        return Err(not_resumable());
    }
    let action = decision.get("action_id").cloned().unwrap_or(Value::Null);
    stamp_card(st, user_id, meta_str(&row, "card_message_id"), Some(&body.request_id), "submitted_action", action, false).await;
    let session = meta_str(&row, "session_id").map(str::to_owned).unwrap_or_else(|| checkpoint.session_id().to_owned());
    let kind = if state.job_kind == "build" { JobKind::Build } else { JobKind::Workflow };
    let meta = JobMeta {
        mode: meta_str(&row, "mode").unwrap_or("run").to_owned(),
        only: row.job_metadata.as_ref().and_then(|m| m.get("only")).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default(),
        input_value: meta_str(&row, "input_value").unwrap_or_default().to_owned(),
        durable: true,
    };
    let job = Job::resumed(job_id, &row.flow_id, user_id, &session, kind, &row.created_timestamp, seq_base.max(0) as u64, meta);
    st.jobs.insert(job.clone());
    crate::routes::workflows::follow_job(st, &job);
    let mut decisions = HashMap::new();
    decisions.insert(body.request_id.clone(), decision);
    let opts = SinkOptions { job_events: true, outputs: state.outputs, seq_start: seq_base, ..SinkOptions::default() };
    exec::spawn_run_with(st, job, row.flow_id.clone(), data, input, ExecMode::Resume(Box::new(checkpoint), decisions), opts);
    Ok(json!({"job_id": job_id, "status": "resuming", "message": "Resume accepted"}))
}

/// Cancel a suspended job of the caller (stop route). Returns false when the job is not suspended.
pub(crate) async fn cancel_suspended(st: &AppState, user_id: &str, job_id: &str) -> ApiResult<bool> {
    let Some(row) = st.store.get_job(user_id, job_id).await? else { return Ok(false) };
    if row.status != "suspended" {
        return Ok(false);
    }
    st.store.update_job(job_id, "cancelled", Some(&now()), None, None).await?;
    stamp_card(st, user_id, meta_str(&row, "card_message_id"), None, "superseded", Value::Bool(true), true).await;
    if let Some(j) = st.jobs.get_owned(job_id, user_id) {
        j.set_status(crate::jobs::JobStatus::Cancelled);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use weftra_core::hitl::PauseOption;

    #[test]
    fn card_stamping_respects_request_id_and_open_state() {
        let req = PauseRequest::new("H-1:j", "node_input", "ok?", vec![PauseOption::new("approve", "Approve")]);
        let mut blocks = card_blocks(&req, "j");
        assert_eq!(blocks[0]["contents"][0]["allowed_decisions"], json!(["approve"]));
        assert!(!stamp_blocks(&mut blocks, Some("other"), "submitted_action", json!("approve"), false));
        assert!(stamp_blocks(&mut blocks, Some("H-1:j"), "submitted_action", json!("approve"), false));
        assert_eq!(blocks[0]["contents"][0]["submitted_action"], "approve");
        // answered cards are never marked superseded
        assert!(!stamp_blocks(&mut blocks, None, "superseded", json!(true), true));
    }
}
