//! The leased dispatcher (Langflow `services/triggers/dispatcher.py`): claim ledger rows, start one v2
//! background job each, account for them.
//!
//! * a claim is a guarded UPDATE on `state = 'pending'` with a 60 s lease; an expired lease returns the
//!   row to the queue (or attaches the job it already started);
//! * the job id is found again through its stable idempotency key `trg:<event id>`, so a dispatcher that
//!   died after starting a job never starts a second one;
//! * failures to *start* a job (missing or unreadable flow data, storage errors, expired leases) retry
//!   with exponential backoff until `max_attempts`, then the row is `dead`; a job that ran and failed
//!   closes the row as `failed` (`job_failed`), like Langflow (a flow with side effects is not re-run);
//! * per-trigger `concurrency_limit` counts claimed and dispatched rows.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};

use super::store::{event_state, state, TriggerEventRow, TriggerRow, TriggerStore};
use super::{ts, TriggerSettings, TRIGGER_EVENT_FIELD};
use crate::exec::{self, ExecMode, RunInput};
use crate::jobs::{Job, JobKind};
use crate::model::JobRow;
use crate::sink::SinkOptions;
use crate::state::AppState;
use crate::store::{StoreError, StoreResult};

/// Trigger states whose events still run (a paused, expired or dead trigger retires its queue).
const DISPATCHABLE: &[&str] = &[state::ACTIVE, state::PENDING, state::ERROR, state::NEEDS_RECONNECT];

/// One dispatcher pass at `now` with the default settings: sweep expired leases, close events whose
/// job ended, then claim and dispatch due events. Returns how many jobs were started.
pub async fn dispatch_pass(state: &AppState, owner: &str, now: DateTime<Utc>) -> StoreResult<usize> {
    run_pass(state, owner, now, &TriggerSettings::default()).await
}

pub(crate) async fn run_pass(st: &AppState, owner: &str, now: DateTime<Utc>, settings: &TriggerSettings) -> StoreResult<usize> {
    let Some(store) = st.store.triggers() else { return Ok(0) };
    sweep_expired_claims(st, store, now, settings).await?;
    reconcile_dispatched(st, store, now).await?;
    let lease_until = now + Duration::from_std(settings.lease_ttl).unwrap_or(Duration::seconds(60));
    let claimed = store.claim_trigger_events(owner, &ts(now), &ts(lease_until), settings.max_events_per_poll).await?;
    let mut started = 0;
    for ev in claimed {
        // one row's failure must not stop the batch
        match dispatch_event(st, store, ev, owner, now, settings).await {
            Ok(true) => started += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!("trigger dispatch failed: {e}"),
        }
    }
    Ok(started)
}

/// What a trigger component's `Event` output receives.
pub(crate) fn event_envelope(t: &TriggerRow, e: &TriggerEventRow) -> Value {
    json!({
        "trigger_id": t.id, "event_id": e.id, "kind": t.kind, "provider": t.provider,
        "dedupe_key": e.dedupe_key, "attempt": e.attempt, "payload": e.payload,
    })
}

/// Session of a dispatched run: the payload's `session_key`, else `trigger:<id>` (`shared`) or
/// `trigger:<id>:<event id>` (`per_event`).
pub(crate) fn session_for(t: &TriggerRow, e: &TriggerEventRow) -> String {
    if let Some(k) = e.payload.get("session_key").and_then(Value::as_str).filter(|k| !k.trim().is_empty()) {
        return k.to_owned();
    }
    if t.session_policy == "shared" {
        format!("trigger:{}", t.id)
    } else {
        format!("trigger:{}:{}", t.id, e.id)
    }
}

fn idempotency_key(e: &TriggerEventRow) -> String {
    format!("trg:{}", e.id)
}

fn backoff(attempt: i64, settings: &TriggerSettings) -> Duration {
    let base = settings.retry_backoff_base.as_secs_f64();
    let delay = base * 2f64.powi((attempt - 1).clamp(0, 30) as i32);
    Duration::milliseconds((delay.min(settings.retry_backoff_cap.as_secs_f64()) * 1000.0) as i64)
}

/// Close a row (guarded on the state it was read in and its lease holder).
async fn terminalize(store: &dyn TriggerStore, e: &TriggerEventRow, to: &str, error: Option<String>, now: DateTime<Utc>) -> StoreResult<bool> {
    let mut next = e.clone();
    next.state = to.into();
    next.error = error;
    next.lease_owner = None;
    next.lease_expires_at = None;
    next.updated_at = ts(now);
    store.update_trigger_event(&next, &e.state, e.lease_owner.as_deref()).await
}

/// Return a failed start to the queue with backoff, or dead-letter it at the attempt limit.
async fn schedule_retry(store: &dyn TriggerStore, e: &TriggerEventRow, max_attempts: i64, error: String, now: DateTime<Utc>, settings: &TriggerSettings) -> StoreResult<bool> {
    let attempt = e.attempt + 1;
    let mut next = e.clone();
    next.attempt = attempt;
    next.lease_owner = None;
    next.lease_expires_at = None;
    next.error = Some(error);
    next.updated_at = ts(now);
    if attempt >= max_attempts {
        next.state = event_state::DEAD.into();
        tracing::warn!("trigger event {} dead-lettered after {attempt} attempts", e.id);
    } else {
        next.state = event_state::PENDING.into();
        next.available_at = ts(now + backoff(attempt, settings));
    }
    store.update_trigger_event(&next, &e.state, e.lease_owner.as_deref()).await
}

/// Record the job of a row (and the trigger's `last_fired_at`).
async fn record_dispatched(store: &dyn TriggerStore, t: &TriggerRow, e: &TriggerEventRow, job_id: &str, session: &str, now: DateTime<Utc>) -> StoreResult<bool> {
    let mut next = e.clone();
    next.state = event_state::DISPATCHED.into();
    next.job_id = Some(job_id.to_owned());
    next.session_id = Some(session.to_owned());
    next.error = None;
    next.lease_owner = None;
    next.lease_expires_at = None;
    next.updated_at = ts(now);
    let ok = store.update_trigger_event(&next, &e.state, e.lease_owner.as_deref()).await?;
    if ok {
        if let Some(mut fresh) = store.get_trigger_global(&t.id).await? {
            fresh.last_fired_at = Some(ts(now));
            store.update_trigger(&fresh).await?;
        }
    }
    Ok(ok)
}

/// A job already started for this row (by an earlier holder of the lease).
async fn existing_job(st: &AppState, t: &TriggerRow, e: &TriggerEventRow) -> StoreResult<Option<JobRow>> {
    st.store.find_job_by_dedupe(&t.user_id, &idempotency_key(e)).await
}

async fn sweep_expired_claims(st: &AppState, store: &dyn TriggerStore, now: DateTime<Utc>, settings: &TriggerSettings) -> StoreResult<()> {
    for e in store.list_trigger_events_in_state(event_state::CLAIMED, Some(&ts(now)), 100).await? {
        let Some(t) = store.get_trigger_global(&e.trigger_id).await? else {
            terminalize(store, &e, event_state::FAILED, Some("trigger_missing".into()), now).await?;
            continue;
        };
        if let Some(job) = existing_job(st, &t, &e).await? {
            let session = job.job_metadata.as_ref().and_then(|m| m.get("session_id")).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| session_for(&t, &e));
            record_dispatched(store, &t, &e, &job.job_id, &session, now).await?;
            continue;
        }
        schedule_retry(store, &e, t.max_attempts, "lease_expired".into(), now, settings).await?;
    }
    Ok(())
}

async fn reconcile_dispatched(st: &AppState, store: &dyn TriggerStore, now: DateTime<Utc>) -> StoreResult<()> {
    for e in store.list_trigger_events_in_state(event_state::DISPATCHED, None, 200).await? {
        let Some(job_id) = e.job_id.as_deref() else { continue };
        let Some(t) = store.get_trigger_global(&e.trigger_id).await? else { continue };
        let Some(job) = st.store.get_job(&t.user_id, job_id).await? else { continue };
        match job.status.as_str() {
            "completed" => {
                terminalize(store, &e, event_state::COMPLETED, None, now).await?;
            }
            "failed" | "cancelled" | "timed_out" => {
                terminalize(store, &e, event_state::FAILED, Some(format!("job_{}", job.status)), now).await?;
            }
            // queued / in_progress / suspended (waiting for a human): still in flight
            _ => {}
        }
    }
    Ok(())
}

/// Turn one claimed row into one background job, or account for why not. True when a job started.
async fn dispatch_event(st: &AppState, store: &dyn TriggerStore, e: TriggerEventRow, owner: &str, now: DateTime<Utc>, settings: &TriggerSettings) -> StoreResult<bool> {
    debug_assert_eq!(e.lease_owner.as_deref(), Some(owner));
    let Some(t) = store.get_trigger_global(&e.trigger_id).await? else {
        terminalize(store, &e, event_state::FAILED, Some("trigger_missing".into()), now).await?;
        return Ok(false);
    };
    if !DISPATCHABLE.contains(&t.state.as_str()) {
        terminalize(store, &e, event_state::FAILED, Some(format!("trigger_{}", t.state)), now).await?;
        return Ok(false);
    }
    match st.store.get_user(&t.user_id).await? {
        Some(u) if u.is_active => {}
        _ => {
            terminalize(store, &e, event_state::FAILED, Some("owner_inactive".into()), now).await?;
            return Ok(false);
        }
    }
    if let Some(job) = existing_job(st, &t, &e).await? {
        let session = job.job_metadata.as_ref().and_then(|m| m.get("session_id")).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| session_for(&t, &e));
        return record_dispatched(store, &t, &e, &job.job_id, &session, now).await;
    }
    match start_job(st, &t, &e).await {
        Ok((job_id, session)) => record_dispatched(store, &t, &e, &job_id, &session, now).await,
        Err(reason) => {
            // a racing start of the same row may have committed its job: attach it instead of retrying
            if let Some(job) = existing_job(st, &t, &e).await? {
                return record_dispatched(store, &t, &e, &job.job_id, &session_for(&t, &e), now).await;
            }
            tracing::warn!("trigger {} could not start event {}: {reason}", t.id, e.id);
            schedule_retry(store, &e, t.max_attempts, format!("submit_failed: {reason}"), now, settings).await?;
            Ok(false)
        }
    }
}

/// The graph a trigger runs: its pinned flow version, else the saved flow.
async fn graph_of(st: &AppState, t: &TriggerRow, flow: &crate::model::Flow) -> Result<weftra_core::wire::FlowData, String> {
    let override_data = match &t.pinned_version_id {
        Some(v) => {
            let version = st.store.get_flow_version(&t.flow_id, v).await.map_err(|e| e.to_string())?.ok_or_else(|| "pinned flow version not found".to_owned())?;
            Some(version.data.ok_or_else(|| "pinned flow version has no data".to_owned())?)
        }
        None => None,
    };
    exec::flow_graph(flow, override_data).map_err(|e| e.detail.as_str().map(str::to_owned).unwrap_or_else(|| e.detail.to_string()))
}

/// Create the durable job row (idempotency key `trg:<event id>`) and start the run as the trigger owner.
async fn start_job(st: &AppState, t: &TriggerRow, e: &TriggerEventRow) -> Result<(String, String), String> {
    let flow = st.store.get_flow(&t.user_id, &t.flow_id).await.map_err(|e| e.to_string())?.ok_or_else(|| "flow not found".to_owned())?;
    let data = graph_of(st, t, &flow).await?;
    let session = session_for(t, e);
    let mut tweaks = weftra_core::tweaks::Tweaks::new();
    if let Some(node) = &t.node_id {
        let mut fields = Map::new();
        fields.insert(TRIGGER_EVENT_FIELD.into(), Value::String(event_envelope(t, e).to_string()));
        tweaks.insert(node.clone(), fields);
    }
    let job: Arc<Job> = Job::new(&flow.id, &flow.user_id, &session, JobKind::Workflow);
    let row = JobRow {
        job_id: job.id.clone(),
        flow_id: job.flow_id.clone(),
        user_id: job.user_id.clone(),
        status: "queued".into(),
        kind: "workflow".into(),
        created_timestamp: job.created.clone(),
        finished_timestamp: None,
        dedupe_key: Some(idempotency_key(e)),
        job_metadata: Some(json!({"session_id": session, "mode": "background", "trigger_id": t.id, "trigger_event_id": e.id})),
        result: None,
        error: None,
        checkpoint: None,
        resume_state: None,
    };
    match st.store.create_job(&row).await {
        Ok(()) => {}
        Err(StoreError::Conflict(_)) => return Err("a job for this event already exists".into()),
        Err(err) => return Err(err.to_string()),
    }
    st.store.update_job(&job.id, "in_progress", None, None, None).await.map_err(|e| e.to_string())?;
    job.set_meta(|m| {
        m.mode = "background".into();
        m.durable = true;
    });
    st.jobs.insert(job.clone());
    crate::routes::workflows::follow_job(st, &job);
    let input = RunInput {
        input_value: Some(String::new()),
        input_type: "any".into(),
        output_type: "any".into(),
        session_id: Some(session.clone()),
        tweaks,
        ..RunInput::default()
    };
    let opts = SinkOptions { job_events: true, outputs: Some(false), ..SinkOptions::default() };
    exec::spawn_run_with(st, job.clone(), flow.id.clone(), data, input, ExecMode::Run, opts);
    Ok((job.id.clone(), session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let s = TriggerSettings::default();
        assert_eq!(backoff(1, &s), Duration::seconds(5));
        assert_eq!(backoff(2, &s), Duration::seconds(10));
        assert_eq!(backoff(4, &s), Duration::seconds(40));
        assert_eq!(backoff(20, &s), Duration::seconds(300));
    }
}
