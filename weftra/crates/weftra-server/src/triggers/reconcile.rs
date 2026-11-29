//! Keep trigger rows in step with the trigger nodes on a flow's canvas (Langflow
//! `services/triggers/reconciliation.py`).
//!
//! The canvas node owns the configuration (cron, timezone, catch-up policy, payload schema, session
//! sharing); the row owns everything else (armed state, pin, signing secret, ledger). A save therefore
//! copies configuration and never arms, pauses or moves a pin, with two exceptions: an invalid schedule
//! takes an `active` trigger to `error` (and a fixed one puts an `error` trigger back to `active`), and a
//! node removed from the canvas pauses its trigger (the ledger survives an accidental delete).
//! Reconciliation never fails a save: problems are logged.

use chrono::Utc;
use serde_json::{json, Map, Value};

use super::store::{state, TriggerRow};
use super::{schedule_timing_changed, ts, validate_schedule_config, KIND_INBOUND_WEBHOOK, KIND_SCHEDULE};
use crate::model::Flow;
use crate::state::AppState;
use crate::store::StoreResult;

/// Why a trigger whose node left the canvas was paused (kept by later clean saves).
pub const NODE_REMOVED_ERROR: &str = "trigger node removed from the flow";

/// Component type -> trigger kind.
fn kind_of(node_type: &str) -> Option<&'static str> {
    match node_type {
        "ScheduleTrigger" => Some(KIND_SCHEDULE),
        "InboundWebhookTrigger" => Some(KIND_INBOUND_WEBHOOK),
        _ => None,
    }
}

fn template_value(node: &Value, field: &str) -> Option<Value> {
    node.pointer(&format!("/data/node/template/{field}/value")).filter(|v| !v.is_null()).cloned()
}

/// `(node id, kind, raw config)` of every trigger node of a flow document.
pub(crate) fn trigger_nodes(data: Option<&Value>) -> Vec<(String, &'static str, Value)> {
    let mut out = vec![];
    for node in data.and_then(|d| d.get("nodes")).and_then(Value::as_array).into_iter().flatten() {
        let Some(kind) = node.pointer("/data/type").and_then(Value::as_str).and_then(kind_of) else { continue };
        let Some(id) = node.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let fields: &[(&str, &str, Value)] = if kind == KIND_SCHEDULE {
            &[("cron_expression", "cron", json!("")), ("timezone", "timezone", json!("UTC")), ("catchup_policy", "catchup_policy", json!("coalesce")), ("share_session", "share_session", json!(false))]
        } else {
            &[("payload_schema", "payload_schema", json!("")), ("share_session", "share_session", json!(false))]
        };
        let mut config = Map::new();
        for (field, key, default) in fields {
            config.insert((*key).to_owned(), template_value(node, field).unwrap_or_else(|| default.clone()));
        }
        out.push((id.to_owned(), kind, Value::Object(config)));
    }
    out
}

/// The stored config of an inbound webhook node: `share_session` and the schema as a JSON object.
pub(crate) fn normalize_webhook_config(config: &Value) -> Result<Value, String> {
    let share = match config.get("share_session") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    let mut out = json!({"share_session": share});
    match config.get("payload_schema") {
        None | Some(Value::Null) => {}
        Some(Value::Object(o)) => out["payload_schema"] = Value::Object(o.clone()),
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(o)) => out["payload_schema"] = Value::Object(o),
            Ok(_) => return Err("The payload schema must be a JSON object.".into()),
            Err(_) => return Err("The payload schema must be valid JSON, or empty to accept any body.".into()),
        },
        Some(_) => return Err("The payload schema must be a JSON object, or empty to accept any body.".into()),
    }
    Ok(out)
}

/// Record whether a row's configuration validates. Returns whether the row changed.
pub(crate) fn apply_config_verdict(row: &mut TriggerRow, error: Option<String>) -> bool {
    let before = (row.state.clone(), row.last_error.clone(), row.next_fire_at.clone());
    match error {
        Some(e) => {
            row.last_error = Some(e);
            if row.state == state::ACTIVE {
                row.state = state::ERROR.into();
            }
        }
        None => {
            if row.state == state::ERROR {
                row.state = state::ACTIVE.into();
                row.next_fire_at = None;
            }
            let owns_error = [state::PENDING, state::ACTIVE, state::PAUSED, state::ERROR].contains(&row.state.as_str());
            if owns_error && row.last_error.as_deref() != Some(NODE_REMOVED_ERROR) {
                row.last_error = None;
            }
        }
    }
    (row.state.clone(), row.last_error.clone(), row.next_fire_at.clone()) != before
}

fn display_name(kind: &str, config: &Value, valid: bool) -> String {
    match (kind, config.get("cron").and_then(Value::as_str)) {
        (KIND_SCHEDULE, Some(c)) if valid && !c.is_empty() => format!("Schedule {c}"),
        (KIND_SCHEDULE, _) => "Schedule".into(),
        _ => "Inbound Webhook".into(),
    }
}

/// Sync the trigger rows of `flow` with its trigger nodes. Returns how many rows were touched; errors are
/// logged and swallowed (a flow save never fails on trigger bookkeeping).
pub async fn reconcile_flow(st: &AppState, flow: &Flow) -> usize {
    match reconcile(st, flow).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!("trigger reconciliation failed for flow {}: {e}", flow.id);
            0
        }
    }
}

async fn reconcile(st: &AppState, flow: &Flow) -> StoreResult<usize> {
    let Some(store) = st.store.triggers() else { return Ok(0) };
    let nodes = trigger_nodes(flow.data.as_ref());
    let existing = store.list_node_triggers(&flow.id).await?;
    let now = ts(Utc::now());
    let mut touched = 0;
    for (node_id, kind, raw) in &nodes {
        let (config, error) = match *kind {
            KIND_SCHEDULE => match validate_schedule_config(raw) {
                Ok(c) => (c, None),
                Err(e) => (raw.clone(), Some(e)),
            },
            _ => match normalize_webhook_config(raw) {
                Ok(c) => (c, None),
                Err(e) => (raw.clone(), Some(e)),
            },
        };
        let policy = if config.get("share_session") == Some(&Value::Bool(true)) { "shared" } else { "per_event" };
        let Some(row) = existing.iter().find(|r| r.node_id.as_deref() == Some(node_id.as_str())) else {
            let row = TriggerRow {
                id: uuid::Uuid::new_v4().to_string(),
                flow_id: flow.id.clone(),
                user_id: flow.user_id.clone(),
                name: display_name(kind, &config, error.is_none()),
                kind: (*kind).to_owned(),
                provider: None,
                node_id: Some(node_id.clone()),
                config,
                state: state::PENDING.into(),
                session_policy: policy.into(),
                concurrency_limit: 1,
                max_attempts: 5,
                public_id: None,
                signing_secret_encrypted: None,
                next_fire_at: None,
                last_fired_at: None,
                last_error: error,
                pinned_version_id: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            store.create_trigger(&row).await?;
            touched += 1;
            continue;
        };
        let mut row = row.clone();
        let mut changed = false;
        if row.config != config || row.session_policy != policy {
            if schedule_timing_changed(&row.config, &config) {
                row.next_fire_at = None;
            }
            row.config = config;
            row.session_policy = policy.into();
            changed = true;
        }
        if *kind == KIND_SCHEDULE {
            changed |= apply_config_verdict(&mut row, error);
        } else if row.state != state::ACTIVE && row.last_error != error && row.last_error.as_deref() != Some(NODE_REMOVED_ERROR) {
            row.last_error = error;
            changed = true;
        }
        if changed {
            row.updated_at = now.clone();
            store.update_trigger(&row).await?;
            touched += 1;
        }
    }
    for mut row in existing {
        let present = row.node_id.as_deref().is_some_and(|n| nodes.iter().any(|(id, _, _)| id == n));
        if present || row.state == state::PAUSED || row.state == state::DEAD {
            continue;
        }
        row.state = state::PAUSED.into();
        row.last_error = Some(NODE_REMOVED_ERROR.into());
        row.updated_at = now.clone();
        store.update_trigger(&row).await?;
        touched += 1;
    }
    Ok(touched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_trigger_nodes_and_their_config() {
        let data = json!({"nodes": [
            {"id": "ScheduleTrigger-1", "data": {"type": "ScheduleTrigger", "node": {"template": {"cron_expression": {"value": "*/5 * * * *"}, "timezone": {"value": "Europe/Lisbon"}}}}},
            {"id": "InboundWebhookTrigger-1", "data": {"type": "InboundWebhookTrigger", "node": {"template": {"payload_schema": {"value": "{\"type\": \"object\"}"}, "share_session": {"value": true}}}}},
            {"id": "ChatOutput-1", "data": {"type": "ChatOutput"}}
        ]});
        let n = trigger_nodes(Some(&data));
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].2, json!({"cron": "*/5 * * * *", "timezone": "Europe/Lisbon", "catchup_policy": "coalesce", "share_session": false}));
        assert_eq!(normalize_webhook_config(&n[1].2).unwrap(), json!({"share_session": true, "payload_schema": {"type": "object"}}));
        assert!(normalize_webhook_config(&json!({"payload_schema": "[1]"})).is_err());
        assert!(trigger_nodes(None).is_empty());
    }

    #[test]
    fn config_verdict_is_symmetric() {
        let mut r = TriggerRow {
            id: "t".into(), flow_id: "f".into(), user_id: "u".into(), name: "n".into(), kind: KIND_SCHEDULE.into(), provider: None, node_id: Some("n1".into()),
            config: json!({}), state: state::ACTIVE.into(), session_policy: "per_event".into(), concurrency_limit: 1, max_attempts: 5, public_id: None,
            signing_secret_encrypted: None, next_fire_at: Some("x".into()), last_fired_at: None, last_error: None, pinned_version_id: None, created_at: String::new(), updated_at: String::new(),
        };
        assert!(apply_config_verdict(&mut r, Some("bad cron".into())));
        assert_eq!((r.state.as_str(), r.last_error.as_deref()), (state::ERROR, Some("bad cron")));
        assert!(apply_config_verdict(&mut r, None));
        assert_eq!((r.state.as_str(), r.last_error.as_deref(), r.next_fire_at.as_deref()), (state::ACTIVE, None, None));
        assert!(!apply_config_verdict(&mut r, None));
    }
}
