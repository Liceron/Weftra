//! Langflow-compatible triggers (spec 10 2.14): schedule (cron) and inbound signed webhook triggers.
//!
//! * `trigger` rows are reconciled from `ScheduleTrigger` / `InboundWebhookTrigger` nodes on every flow
//!   save ([`reconcile_flow`]) and can be created through `/api/v1/triggers`;
//! * producers append to the `trigger_event` ledger: the scheduler ([`scheduler_tick`]), the ingress route
//!   (`POST /api/v1/triggers/ingress/webhook/{public_id}`), `test` and `replay`. `(trigger_id, dedupe_key)`
//!   is unique, so a tick or a redelivery is recorded once;
//! * the dispatcher ([`dispatch_pass`]) leases due events (60 s), starts one v2 background job per event
//!   with the event injected into the trigger node (`event_payload` tweak, read by the node's
//!   `trigger_event` output) and closes the event when the job ends;
//! * [`TriggerWorker`] runs both on one tokio task and stops cleanly on shutdown.

pub mod cron;
pub(crate) mod dispatch;
pub mod ingress;
pub(crate) mod reconcile;
pub(crate) mod scheduler;
pub mod store;

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::StoreResult;

pub use dispatch::dispatch_pass;
pub use reconcile::reconcile_flow;
pub use scheduler::scheduler_tick;
pub use store::{TriggerEventRow, TriggerRow, TriggerStore};

/// Trigger kind of `ScheduleTrigger`.
pub const KIND_SCHEDULE: &str = "schedule";
/// Trigger kind of `InboundWebhookTrigger`.
pub const KIND_INBOUND_WEBHOOK: &str = "inbound_webhook";
/// Template field the dispatcher writes the firing event into (a JSON string, through `tweaks`).
pub const TRIGGER_EVENT_FIELD: &str = "event_payload";

/// Timing of the background loop (Langflow's `trigger_*` settings).
#[derive(Debug, Clone)]
pub struct TriggerSettings {
    /// Run the scheduler and dispatcher loop at all.
    pub enabled: bool,
    /// Pause between passes; also the "on time" window of the `skip` catch-up policy.
    pub poll_interval: Duration,
    /// Lease of a claimed event.
    pub lease_ttl: Duration,
    /// Events claimed per pass.
    pub max_events_per_poll: i64,
    /// First retry delay (doubles per attempt).
    pub retry_backoff_base: Duration,
    /// Retry delay cap.
    pub retry_backoff_cap: Duration,
    /// How far back catch-up and replay reach.
    pub replay_window_days: i64,
    /// Terminal ledger rows older than this are purged.
    pub event_retention_days: i64,
}

impl Default for TriggerSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval: Duration::from_secs(5),
            lease_ttl: Duration::from_secs(60),
            max_events_per_poll: 25,
            retry_backoff_base: Duration::from_secs(5),
            retry_backoff_cap: Duration::from_secs(300),
            replay_window_days: 7,
            event_retention_days: 30,
        }
    }
}

impl TriggerSettings {
    /// Defaults overridden by `WEFTRA_TRIGGERS_ENABLED` / `LANGFLOW_TRIGGER_DISPATCHER_ENABLED` and
    /// `WEFTRA_TRIGGER_POLL_SECS` / `LANGFLOW_TRIGGER_DISPATCHER_POLL_INTERVAL_S` (ours win).
    pub fn from_env() -> Self {
        // ours, then the pre-rename NEXURA_FLOW_* name, then Langflow's
        let var = |ours: &str, theirs: &str| {
            let legacy = ours.replacen("WEFTRA_", "NEXURA_FLOW_", 1);
            std::env::var(ours).ok().or_else(|| std::env::var(legacy).ok()).or_else(|| std::env::var(theirs).ok())
        };
        let mut s = Self::default();
        if let Some(v) = var("WEFTRA_TRIGGERS_ENABLED", "LANGFLOW_TRIGGER_DISPATCHER_ENABLED") {
            s.enabled = !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off");
        }
        if let Some(secs) = var("WEFTRA_TRIGGER_POLL_SECS", "LANGFLOW_TRIGGER_DISPATCHER_POLL_INTERVAL_S").and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| *v > 0.0) {
            s.poll_interval = Duration::from_secs_f64(secs);
        }
        s
    }
}

/// RFC 3339 UTC with milliseconds (the server's timestamp format; sorts lexicographically).
pub(crate) fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Parse a stored timestamp.
pub(crate) fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc))
}

/// The trigger store of the configured backend (501 when the backend has none).
pub(crate) fn store(st: &AppState) -> ApiResult<&dyn TriggerStore> {
    st.store.triggers().ok_or_else(|| ApiError::new(axum::http::StatusCode::NOT_IMPLEMENTED, "this storage backend does not support triggers"))
}

/// Validate a schedule configuration like Langflow's `validate_schedule_config` and return it
/// normalised (`cron` whitespace collapsed, `timezone` and `catchup_policy` defaulted).
pub fn validate_schedule_config(config: &Value) -> Result<Value, String> {
    let expr = config.get("cron").and_then(Value::as_str).filter(|e| e.split_whitespace().count() == 5);
    let Some(expr) = expr else { return Err("Invalid cron expression: a valid five-field cron expression is required.".into()) };
    let cron = cron::CronExpr::parse(expr).map_err(|_| "Invalid cron expression: a valid five-field cron expression is required.".to_owned())?;
    let zone = match config.get("timezone") {
        None | Some(Value::Null) => "UTC".to_owned(),
        Some(Value::String(z)) if !z.trim().is_empty() => z.trim().to_owned(),
        _ => return Err("A non-empty IANA timezone is required.".into()),
    };
    let tz = cron::Tz::parse(&zone).map_err(|_| "Unknown timezone; use an IANA timezone name.".to_owned())?;
    cron.next_fire(Utc::now(), tz).map_err(|_| "Invalid cron expression: it never matches a real date.".to_owned())?;
    let catchup = match config.get("catchup_policy") {
        None | Some(Value::Null) => "coalesce",
        Some(Value::String(c)) if c == "coalesce" || c == "skip" => c.as_str(),
        _ => return Err("catchup_policy must be 'coalesce' or 'skip'.".into()),
    };
    if config.get("share_session").is_some_and(|s| !s.is_boolean()) {
        return Err("share_session must be a boolean.".into());
    }
    let mut out = config.as_object().cloned().unwrap_or_default();
    out.insert("cron".into(), json!(expr.split_whitespace().collect::<Vec<_>>().join(" ")));
    out.insert("timezone".into(), json!(zone));
    out.insert("catchup_policy".into(), json!(catchup));
    Ok(Value::Object(out))
}

/// Only a change of the schedule's clock invalidates the next-fire cursor.
pub(crate) fn schedule_timing_changed(previous: &Value, current: &Value) -> bool {
    let tz = |c: &Value| c.get("timezone").and_then(Value::as_str).unwrap_or("UTC").to_owned();
    previous.get("cron") != current.get("cron") || tz(previous) != tz(current)
}

/// The background scheduler + dispatcher loop. Dropping it without [`TriggerWorker::stop`] leaves the
/// task running until the runtime shuts down.
pub struct TriggerWorker {
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl TriggerWorker {
    /// Start the loop with [`TriggerSettings::from_env`] (a no-op worker when disabled or when the store
    /// has no trigger support).
    pub fn start(state: &AppState) -> Self {
        Self::start_with(state, TriggerSettings::from_env())
    }

    /// Start the loop with explicit settings.
    pub fn start_with(state: &AppState, settings: TriggerSettings) -> Self {
        let cancel = CancellationToken::new();
        if !settings.enabled || state.store.triggers().is_none() {
            return Self { cancel, handle: None };
        }
        let (st, token) = (state.clone(), cancel.clone());
        let handle = tokio::spawn(async move {
            let owner = format!("dispatcher:{}", uuid::Uuid::new_v4());
            let mut last_purge: Option<DateTime<Utc>> = None;
            loop {
                let now = Utc::now();
                if let Err(e) = scheduler::produce_ticks(&st, now, &settings).await {
                    tracing::warn!("trigger scheduler pass failed: {e}");
                }
                let dispatched = match dispatch::run_pass(&st, &owner, now, &settings).await {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::warn!("trigger dispatcher pass failed: {e}");
                        0
                    }
                };
                if last_purge.is_none_or(|t| now - t > chrono::Duration::hours(1)) {
                    last_purge = Some(now);
                    if let Ok(s) = store(&st) {
                        let cutoff = ts(now - chrono::Duration::days(settings.event_retention_days));
                        if let Err(e) = s.purge_trigger_events(&cutoff).await {
                            tracing::warn!("trigger event purge failed: {e}");
                        }
                    }
                }
                // a full batch drains on without waiting
                let pause = if dispatched as i64 >= settings.max_events_per_poll { Duration::ZERO } else { settings.poll_interval };
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(pause) => {}
                }
            }
        });
        Self { cancel, handle: Some(handle) }
    }

    /// Whether a loop task is running.
    pub fn running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    /// Stop the loop after the pass in progress and wait for it.
    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
    }
}

/// One scheduler pass then one dispatcher pass at `now` with default settings (tests and tools drive
/// the loop by hand with a fake clock). Returns `(events produced, events dispatched)`.
pub async fn tick(state: &AppState, owner: &str, now: DateTime<Utc>) -> StoreResult<(usize, usize)> {
    let settings = TriggerSettings::default();
    let produced = scheduler::produce_ticks(state, now, &settings).await?;
    let dispatched = dispatch::run_pass(state, owner, now, &settings).await?;
    Ok((produced, dispatched))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_config_validation_matches_langflow() {
        let ok = validate_schedule_config(&json!({"cron": "0  8 * *  1-5", "share_session": true})).unwrap();
        assert_eq!(ok, json!({"cron": "0 8 * * 1-5", "timezone": "UTC", "catchup_policy": "coalesce", "share_session": true}));
        assert!(validate_schedule_config(&json!({"cron": "@hourly"})).is_err(), "five fields only");
        assert!(validate_schedule_config(&json!({"cron": "0 0 31 2 *"})).unwrap_err().contains("never matches"));
        assert!(validate_schedule_config(&json!({"cron": "* * * * *", "timezone": "Mars/Base"})).is_err());
        assert!(validate_schedule_config(&json!({"cron": "* * * * *", "timezone": ""})).is_err());
        assert!(validate_schedule_config(&json!({"cron": "* * * * *", "catchup_policy": "all"})).is_err());
        assert!(validate_schedule_config(&json!({"cron": "* * * * *", "share_session": "yes"})).is_err());
        assert!(validate_schedule_config(&json!({})).is_err());
        assert!(schedule_timing_changed(&json!({"cron": "* * * * *"}), &json!({"cron": "* * * * *", "timezone": "Europe/Lisbon"})));
        assert!(!schedule_timing_changed(&json!({"cron": "* * * * *"}), &json!({"cron": "* * * * *", "timezone": "UTC", "share_session": true})));
    }
}
