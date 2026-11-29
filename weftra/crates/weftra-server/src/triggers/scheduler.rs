//! The schedule tick producer (Langflow `services/triggers/scheduler.py`).
//!
//! The dedupe key of a tick is the scheduled instant (`tick:<UTC ISO>`), never the wall clock, so a
//! repeated pass over the same window records one event. The first pass over a newly armed trigger only
//! computes `next_fire_at`: arming never back-fills history.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

use super::cron::{CronExpr, Tz};
use super::store::{state, TriggerEventRow, TriggerRow};
use super::{parse_ts, ts, validate_schedule_config, TriggerSettings, KIND_SCHEDULE};
use crate::state::AppState;
use crate::store::StoreResult;

/// Missed ticks reported by one coalesced catch-up event, at most.
pub const MAX_REPORTED_MISSED_TICKS: usize = 100;

/// Python's `datetime.isoformat()` of a UTC instant (`2024-03-10T12:00:00+00:00`), as in Langflow's payloads.
fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::AutoSi, false)
}

/// One pass over every active schedule trigger at `now` with the default settings. Returns how many
/// events were created.
pub async fn scheduler_tick(state: &AppState, now: DateTime<Utc>) -> StoreResult<usize> {
    produce_ticks(state, now, &TriggerSettings::default()).await
}

/// One pass over every active schedule trigger. A trigger whose schedule stopped validating moves to
/// `error` with the reason instead of failing every pass.
pub(crate) async fn produce_ticks(st: &AppState, now: DateTime<Utc>, settings: &TriggerSettings) -> StoreResult<usize> {
    let Some(store) = st.store.triggers() else { return Ok(0) };
    let mut created = 0;
    for t in store.list_triggers_in_state(KIND_SCHEDULE, state::ACTIVE).await? {
        let plan = ticks_for(&t, now, settings);
        if let Ok(TickPlan { event: Some((key, payload)), .. }) = &plan {
            let (_, was_created) = store.append_trigger_event(&TriggerEventRow::new(&t.id, key, payload.clone(), &ts(now))).await?;
            created += usize::from(was_created);
        }
        // write back onto a fresh read, and only while still active: a disable, PATCH or flow save that
        // landed during this pass is not undone
        let Some(mut fresh) = store.get_trigger_global(&t.id).await? else { continue };
        if fresh.state != state::ACTIVE || fresh.config != t.config {
            continue;
        }
        match plan {
            Ok(plan) if fresh.next_fire_at.as_deref() == Some(plan.next_fire_at.as_str()) => continue,
            Ok(plan) => fresh.next_fire_at = Some(plan.next_fire_at),
            Err(e) => {
                tracing::warn!("schedule trigger {} disabled: {e}", t.id);
                fresh.state = state::ERROR.into();
                fresh.last_error = Some(e);
            }
        }
        fresh.updated_at = ts(now);
        store.update_trigger(&fresh).await?;
    }
    Ok(created)
}

/// What one pass owes a trigger: at most one event, and the new cursor.
#[derive(Debug, PartialEq)]
pub(crate) struct TickPlan {
    /// `(dedupe key, payload)`.
    pub event: Option<(String, Value)>,
    /// Next fire strictly after `now`.
    pub next_fire_at: String,
}

/// Langflow's `produce_ticks_for_trigger`: `coalesce` records ONE event for the most recent missed
/// instant (listing the others in `missed_ticks`), `skip` records nothing for missed ticks but still
/// records a tick due within two polling intervals. The replay window bounds the whole catch-up.
pub(crate) fn ticks_for(t: &TriggerRow, now: DateTime<Utc>, settings: &TriggerSettings) -> Result<TickPlan, String> {
    let config = validate_schedule_config(&t.config)?;
    let expr = config["cron"].as_str().unwrap_or_default().to_owned();
    let zone = config["timezone"].as_str().unwrap_or("UTC").to_owned();
    let catchup = config["catchup_policy"].as_str().unwrap_or("coalesce").to_owned();
    let cron = CronExpr::parse(&expr).map_err(|e| e.0)?;
    let tz = Tz::parse(&zone).map_err(|e| e.0)?;
    let next = |after: DateTime<Utc>| cron.next_fire(after, tz).map_err(|e| e.0);
    let previous = t.next_fire_at.as_deref().and_then(parse_ts);
    let Some(previous) = previous else {
        return Ok(TickPlan { event: None, next_fire_at: ts(next(now)?) });
    };
    if previous > now {
        return Ok(TickPlan { event: None, next_fire_at: ts(previous) });
    }
    let window_start = previous.max(now - Duration::days(settings.replay_window_days));
    let scheduled_at = cron.prev_fire(now, tz).map_err(|e| e.0)?;
    let poll = Duration::from_std(settings.poll_interval).unwrap_or(Duration::seconds(5));
    // two intervals: passes start `poll` + pass duration apart, so a tick right after a pass started is
    // seen slightly more than one interval late (Langflow uses one interval)
    let on_time = now - scheduled_at <= poll * 2;
    let mut event = None;
    if scheduled_at >= window_start && (catchup != "skip" || on_time) {
        let mut payload = Map::new();
        payload.insert("scheduled_at".into(), json!(iso(scheduled_at)));
        payload.insert("cron".into(), json!(expr));
        payload.insert("timezone".into(), json!(zone));
        if catchup == "coalesce" {
            let mut missed = vec![];
            let mut cursor = window_start - Duration::seconds(1);
            while missed.len() < MAX_REPORTED_MISSED_TICKS {
                cursor = next(cursor)?;
                if cursor >= scheduled_at {
                    break;
                }
                missed.push(json!(iso(cursor)));
            }
            if !missed.is_empty() {
                payload.insert("missed_ticks".into(), Value::Array(missed));
            }
        }
        event = Some((format!("tick:{}", iso(scheduled_at)), Value::Object(payload)));
    }
    Ok(TickPlan { event, next_fire_at: ts(next(now)?) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        parse_ts(s).unwrap()
    }

    fn trig(config: Value, next: Option<&str>) -> TriggerRow {
        TriggerRow {
            id: "t1".into(),
            flow_id: "f".into(),
            user_id: "u".into(),
            name: "s".into(),
            kind: KIND_SCHEDULE.into(),
            provider: None,
            node_id: None,
            config,
            state: state::ACTIVE.into(),
            session_policy: "per_event".into(),
            concurrency_limit: 1,
            max_attempts: 5,
            public_id: None,
            signing_secret_encrypted: None,
            next_fire_at: next.map(str::to_owned),
            last_fired_at: None,
            last_error: None,
            pinned_version_id: None,
            created_at: "2024-01-01T00:00:00.000Z".into(),
            updated_at: "2024-01-01T00:00:00.000Z".into(),
        }
    }

    #[test]
    fn first_sight_arms_without_firing() {
        let p = ticks_for(&trig(json!({"cron": "0 * * * *"}), None), at("2024-03-10T12:30:00Z"), &TriggerSettings::default()).unwrap();
        assert_eq!(p, TickPlan { event: None, next_fire_at: "2024-03-10T13:00:00.000Z".into() });
    }

    #[test]
    fn due_tick_fires_once_per_window() {
        let t = trig(json!({"cron": "0 * * * *", "timezone": "Europe/Lisbon"}), Some("2024-03-10T13:00:00.000Z"));
        let s = TriggerSettings::default();
        assert_eq!(ticks_for(&t, at("2024-03-10T12:59:59Z"), &s).unwrap().event, None, "not yet due");
        let p = ticks_for(&t, at("2024-03-10T13:00:02Z"), &s).unwrap();
        let (key, payload) = p.event.unwrap();
        assert_eq!(key, "tick:2024-03-10T13:00:00+00:00");
        assert_eq!(payload, json!({"scheduled_at": "2024-03-10T13:00:00+00:00", "cron": "0 * * * *", "timezone": "Europe/Lisbon"}));
        assert_eq!(p.next_fire_at, "2024-03-10T14:00:00.000Z");
    }

    #[test]
    fn coalesce_reports_missed_ticks_and_skip_drops_them() {
        // down from 13:00 to 16:20: 13, 14, 15, 16 were missed
        let s = TriggerSettings::default();
        let t = trig(json!({"cron": "0 * * * *"}), Some("2024-03-10T13:00:00.000Z"));
        let (key, payload) = ticks_for(&t, at("2024-03-10T16:20:00Z"), &s).unwrap().event.unwrap();
        assert_eq!(key, "tick:2024-03-10T16:00:00+00:00", "one event for the latest instant");
        assert_eq!(payload["missed_ticks"], json!(["2024-03-10T13:00:00+00:00", "2024-03-10T14:00:00+00:00", "2024-03-10T15:00:00+00:00"]));
        let t = trig(json!({"cron": "0 * * * *", "catchup_policy": "skip"}), Some("2024-03-10T13:00:00.000Z"));
        let p = ticks_for(&t, at("2024-03-10T16:20:00Z"), &s).unwrap();
        assert_eq!(p.event, None);
        assert_eq!(p.next_fire_at, "2024-03-10T17:00:00.000Z");
        // skip still fires a tick that is due within two polling intervals (a pass that started just
        // before the tick sees it one interval plus the pass duration late)
        assert!(ticks_for(&t, at("2024-03-10T16:00:03Z"), &s).unwrap().event.is_some());
        let t = trig(json!({"cron": "0 * * * *", "catchup_policy": "skip"}), Some("2024-03-10T16:00:00.000Z"));
        assert!(ticks_for(&t, at("2024-03-10T16:00:06Z"), &s).unwrap().event.is_some(), "poll + 1 s late is still on time");
        assert!(ticks_for(&t, at("2024-03-10T16:00:11Z"), &s).unwrap().event.is_none(), "beyond two intervals it was missed");
    }

    #[test]
    fn catch_up_is_bounded_by_the_replay_window() {
        let s = TriggerSettings::default();
        let t = trig(json!({"cron": "0 0 * * *"}), Some("2024-01-01T00:00:00.000Z"));
        let (_, payload) = ticks_for(&t, at("2024-03-10T12:00:00Z"), &s).unwrap().event.unwrap();
        assert_eq!(payload["missed_ticks"].as_array().unwrap().len(), 6, "{payload}");
        assert_eq!(payload["missed_ticks"][0], "2024-03-04T00:00:00+00:00");
    }

    #[test]
    fn invalid_schedule_is_an_error() {
        assert!(ticks_for(&trig(json!({"cron": "nope"}), None), Utc::now(), &TriggerSettings::default()).is_err());
    }
}
