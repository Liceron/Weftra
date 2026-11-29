//! `/api/v1/triggers` (Langflow `api/v1/triggers.py`) and the unauthenticated ingress route
//! `POST /api/v1/triggers/ingress/{provider}/{public_id}` (`api/v1/trigger_ingress.py`, provider `webhook`).
//!
//! Triggers ride the flow they fire: every route first checks that the flow (or the trigger) belongs to
//! the caller, and a foreign id answers 404 like a missing one. The ingress route answers every refusal
//! with the same `404 {"detail": "Not found"}` so it is not an oracle for which ids exist.

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::routes::both;
use crate::state::AppState;
use crate::triggers::store::state;
use crate::triggers::{self, ingress, ts, validate_schedule_config, TriggerEventRow, TriggerRow, KIND_INBOUND_WEBHOOK, KIND_SCHEDULE};

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/triggers", get(list_triggers).post(create_trigger));
    let r = both(r, "/api/v1/triggers/{id}", get(get_trigger).patch(update_trigger).delete(delete_trigger));
    let r = both(r, "/api/v1/triggers/{id}/enable", post(enable));
    let r = both(r, "/api/v1/triggers/{id}/disable", post(disable));
    let r = both(r, "/api/v1/triggers/{id}/pin", post(pin));
    let r = both(r, "/api/v1/triggers/{id}/events", get(list_events));
    let r = both(r, "/api/v1/triggers/{id}/replay", post(replay));
    let r = both(r, "/api/v1/triggers/{id}/test", post(test_trigger));
    let r = both(r, "/api/v1/triggers/{id}/ingress", get(get_ingress));
    let r = both(r, "/api/v1/triggers/{id}/signing-secret", post(rotate_secret));
    both(r, "/api/v1/triggers/ingress/{provider}/{public_id}", post(receive_delivery))
}

const MAX_PAGE: i64 = 200;
/// Kinds created only by adding their component to a flow (vendor triggers, spec 10 2.15: out of scope).
const CANVAS_ONLY_PREFIXES: &[&str] = &["slack.", "microsoft.", "google."];

fn not_found() -> ApiError {
    ApiError::not_found("Trigger not found")
}

fn now() -> String {
    ts(Utc::now())
}

fn parse_body(body: &[u8]) -> ApiResult<Map<String, Value>> {
    let text = if body.iter().all(u8::is_ascii_whitespace) { &b"{}"[..] } else { body };
    match serde_json::from_slice::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(ApiError::unprocessable("the request body must be a JSON object")),
        Err(e) => Err(ApiError::unprocessable(format!("invalid request body: {e}"))),
    }
}

fn reject_unknown(m: &Map<String, Value>, allowed: &[&str]) -> ApiResult<()> {
    match m.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(ApiError::unprocessable(format!("Extra inputs are not permitted: '{k}'"))),
        None => Ok(()),
    }
}

/// An optional string field (`Ok(None)` when absent or null).
fn opt_str(m: &Map<String, Value>, key: &str) -> ApiResult<Option<String>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ApiError::unprocessable(format!("{key} must be a string"))),
    }
}

fn int_in(m: &Map<String, Value>, key: &str, lo: i64, hi: i64) -> ApiResult<Option<i64>> {
    match m.get(key) {
        None => Ok(None),
        Some(v) => match v.as_i64() {
            Some(n) if (lo..=hi).contains(&n) => Ok(Some(n)),
            _ => Err(ApiError::unprocessable(format!("{key} must be an integer between {lo} and {hi}"))),
        },
    }
}

fn valid_kind(kind: &str) -> bool {
    // ^[a-z][a-z0-9_]*(\.[a-z0-9_]+)*$
    let mut parts = kind.split('.');
    let first = parts.next().unwrap_or_default();
    let segment = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    first.starts_with(|c: char| c.is_ascii_lowercase()) && segment(first) && parts.all(segment) && kind.len() <= 64
}

fn session_policy(m: &Map<String, Value>) -> ApiResult<Option<String>> {
    match opt_str(m, "session_policy")? {
        None => Ok(None),
        Some(p) if p == "per_event" || p == "shared" => Ok(Some(p)),
        Some(_) => Err(ApiError::unprocessable("session_policy must be 'per_event' or 'shared'")),
    }
}

fn binding(m: &Map<String, Value>) -> ApiResult<()> {
    match opt_str(m, "binding_target")?.as_deref() {
        None | Some("flow") => {}
        Some("deployment") => return Err(ApiError::unprocessable("Deployment bindings are not supported; bind the trigger to its flow.")),
        Some(_) => return Err(ApiError::unprocessable("binding_target must be 'flow' or 'deployment'")),
    }
    if m.get("deployment_id").is_some_and(|v| !v.is_null()) {
        return Err(ApiError::unprocessable("Deployment bindings are not supported; bind the trigger to its flow."));
    }
    if m.get("connection_id").is_some_and(|v| !v.is_null()) {
        return Err(ApiError::unprocessable("Connections are not supported; this trigger cannot reference one."));
    }
    Ok(())
}

fn reject_mechanism(config: &Value) -> ApiResult<()> {
    if config.get("mechanism_id").is_some() {
        return Err(ApiError::unprocessable("mechanism_id is derived from the trigger's connection and cannot be set."));
    }
    Ok(())
}

async fn owned_flow(st: &AppState, p: &Principal, flow_id: &str) -> ApiResult<crate::model::Flow> {
    st.store.get_flow(&p.user_id, flow_id).await?.ok_or_else(not_found)
}

async fn owned_trigger(st: &AppState, p: &Principal, id: &str) -> ApiResult<TriggerRow> {
    let t = triggers::store(st)?.get_trigger(&p.user_id, id).await?.ok_or_else(not_found)?;
    // the flow must still be the caller's (it always is: triggers follow their flow's owner)
    owned_flow(st, p, &t.flow_id).await?;
    Ok(t)
}

/// A version of the trigger's own flow, with data.
async fn check_version(st: &AppState, p: &Principal, flow_id: &str, version_id: &str) -> ApiResult<()> {
    let v = st.store.get_owned_flow_version(&p.user_id, version_id).await?;
    match v {
        Some(v) if v.flow_id == flow_id => {
            if v.data.is_none() {
                return Err(ApiError::unprocessable("A trigger cannot pin a flow version without flow data."));
            }
            Ok(())
        }
        _ => Err(ApiError::not_found("Flow version not found for this trigger's flow.")),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    flow_id: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

fn page(limit: Option<i64>, offset: Option<i64>) -> ApiResult<(i64, i64)> {
    let limit = limit.unwrap_or(50);
    let offset = offset.unwrap_or(0);
    if !(1..=MAX_PAGE).contains(&limit) || offset < 0 {
        return Err(ApiError::unprocessable(format!("limit must be between 1 and {MAX_PAGE} and offset at least 0")));
    }
    Ok((limit, offset))
}

async fn list_triggers(State(st): State<AppState>, p: Principal, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    let flow_id = q.flow_id.filter(|f| !f.is_empty()).ok_or_else(|| ApiError::unprocessable("query parameter flow_id is required"))?;
    let (limit, offset) = page(q.limit, q.offset)?;
    owned_flow(&st, &p, &flow_id).await?;
    let rows = triggers::store(&st)?.list_triggers(&p.user_id, &flow_id, limit, offset).await?;
    Ok(Json(Value::Array(rows.iter().map(TriggerRow::to_read).collect())))
}

async fn create_trigger(State(st): State<AppState>, p: Principal, body: Bytes) -> ApiResult<(StatusCode, Json<Value>)> {
    let m = parse_body(&body)?;
    reject_unknown(&m, &["flow_id", "state", "name", "kind", "provider", "node_id", "connection_id", "config", "binding_target", "deployment_id", "flow_version_id", "session_policy", "concurrency_limit", "max_attempts"])?;
    let flow_id = opt_str(&m, "flow_id")?.ok_or_else(|| ApiError::unprocessable("flow_id is required"))?;
    let name = opt_str(&m, "name")?.filter(|n| !n.is_empty() && n.len() <= 255).ok_or_else(|| ApiError::unprocessable("name is required (1-255 characters)"))?;
    let kind = opt_str(&m, "kind")?.filter(|k| valid_kind(k)).ok_or_else(|| ApiError::unprocessable("kind must be lowercase and dot-separated, for example 'schedule'"))?;
    let provider = opt_str(&m, "provider")?;
    if provider.as_deref().is_some_and(|p| p.is_empty() || p.len() > 64 || !p.starts_with(|c: char| c.is_ascii_lowercase()) || !p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')) {
        return Err(ApiError::unprocessable("provider must be lowercase"));
    }
    let node_id = opt_str(&m, "node_id")?;
    if node_id.as_ref().is_some_and(|n| n.len() > 255) {
        return Err(ApiError::unprocessable("node_id may be at most 255 characters"));
    }
    let start_state = opt_str(&m, "state")?.unwrap_or_else(|| state::PENDING.into());
    if ![state::PENDING, state::ACTIVE, state::PAUSED, state::EXPIRED, state::NEEDS_RECONNECT, state::ERROR, state::DEAD].contains(&start_state.as_str()) {
        return Err(ApiError::unprocessable("unknown trigger state"));
    }
    binding(&m)?;
    let policy = session_policy(&m)?.unwrap_or_else(|| "per_event".into());
    let concurrency = int_in(&m, "concurrency_limit", 1, 100)?.unwrap_or(1);
    let attempts = int_in(&m, "max_attempts", 1, 20)?.unwrap_or(5);
    let mut config = match m.get("config") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(o)) => Value::Object(o.clone()),
        Some(_) => return Err(ApiError::unprocessable("config must be an object")),
    };
    let flow = owned_flow(&st, &p, &flow_id).await?;
    if CANVAS_ONLY_PREFIXES.iter().any(|pre| kind.starts_with(pre)) {
        return Err(ApiError::unprocessable(format!("A '{kind}' trigger is created by adding its component to the flow, not through this API.")));
    }
    reject_mechanism(&config)?;
    let pinned = opt_str(&m, "flow_version_id")?;
    if let Some(v) = &pinned {
        check_version(&st, &p, &flow.id, v).await?;
    }
    if kind == KIND_SCHEDULE && (config.as_object().is_some_and(|o| !o.is_empty()) || start_state == state::ACTIVE) {
        config = validate_schedule_config(&config).map_err(ApiError::unprocessable)?;
    }
    let ts = now();
    let row = TriggerRow {
        id: uuid::Uuid::new_v4().to_string(),
        flow_id: flow.id.clone(),
        user_id: flow.user_id.clone(),
        name,
        kind,
        provider,
        node_id,
        config,
        state: start_state,
        session_policy: policy,
        concurrency_limit: concurrency,
        max_attempts: attempts,
        public_id: None,
        signing_secret_encrypted: None,
        next_fire_at: None,
        last_fired_at: None,
        last_error: None,
        pinned_version_id: pinned,
        created_at: ts.clone(),
        updated_at: ts,
    };
    triggers::store(&st)?.create_trigger(&row).await.map_err(|e| match e {
        crate::store::StoreError::Conflict(_) => ApiError::conflict("A trigger already exists for this node."),
        other => other.into(),
    })?;
    Ok((StatusCode::CREATED, Json(row.to_read())))
}

async fn get_trigger(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(owned_trigger(&st, &p, &id).await?.to_read()))
}

async fn update_trigger(State(st): State<AppState>, p: Principal, Path(id): Path<String>, body: Bytes) -> ApiResult<Json<Value>> {
    let m = parse_body(&body)?;
    reject_unknown(&m, &["name", "config", "connection_id", "binding_target", "deployment_id", "flow_version_id", "session_policy", "concurrency_limit", "max_attempts"])?;
    for k in ["name", "config", "binding_target", "session_policy", "concurrency_limit", "max_attempts"] {
        if m.get(k).is_some_and(Value::is_null) {
            return Err(ApiError::unprocessable(format!("{k}: This field cannot be null.")));
        }
    }
    let mut t = owned_trigger(&st, &p, &id).await?;
    binding(&m)?;
    if CANVAS_ONLY_PREFIXES.iter().any(|pre| t.kind.starts_with(pre)) && m.contains_key("config") {
        return Err(ApiError::unprocessable("This trigger's configuration and connection are set on its component in the flow."));
    }
    if let Some(name) = opt_str(&m, "name")? {
        if name.is_empty() || name.len() > 255 {
            return Err(ApiError::unprocessable("name must be 1-255 characters"));
        }
        t.name = name;
    }
    if let Some(policy) = session_policy(&m)? {
        t.session_policy = policy;
    }
    if let Some(n) = int_in(&m, "concurrency_limit", 1, 100)? {
        t.concurrency_limit = n;
    }
    if let Some(n) = int_in(&m, "max_attempts", 1, 20)? {
        t.max_attempts = n;
    }
    if m.contains_key("flow_version_id") {
        let v = opt_str(&m, "flow_version_id")?;
        if let Some(v) = &v {
            check_version(&st, &p, &t.flow_id, v).await?;
        }
        t.pinned_version_id = v;
    }
    if let Some(config) = m.get("config") {
        let Value::Object(_) = config else { return Err(ApiError::unprocessable("config must be an object")) };
        reject_mechanism(config)?;
        let mut config = config.clone();
        if t.kind == KIND_SCHEDULE {
            config = validate_schedule_config(&config).map_err(ApiError::unprocessable)?;
            if triggers::schedule_timing_changed(&t.config, &config) {
                t.next_fire_at = None;
            }
            triggers::reconcile::apply_config_verdict(&mut t, None);
        }
        t.config = config;
    }
    t.updated_at = now();
    triggers::store(&st)?.update_trigger(&t).await?;
    Ok(Json(t.to_read()))
}

async fn delete_trigger(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let t = owned_trigger(&st, &p, &id).await?;
    triggers::store(&st)?.delete_trigger(&p.user_id, &t.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn enable(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let mut t = owned_trigger(&st, &p, &id).await?;
    if t.state == state::DEAD {
        return Err(ApiError::conflict(format!("Trigger in state '{}' cannot be enabled.", t.state)));
    }
    if t.kind == KIND_SCHEDULE {
        t.config = validate_schedule_config(&t.config).map_err(ApiError::conflict)?;
    }
    // re-arming starts from now; an idempotent enable keeps the due tick
    if t.state != state::ACTIVE {
        t.next_fire_at = None;
    }
    t.state = state::ACTIVE.into();
    t.last_error = None;
    t.updated_at = now();
    triggers::store(&st)?.update_trigger(&t).await?;
    Ok(Json(t.to_read()))
}

async fn disable(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let mut t = owned_trigger(&st, &p, &id).await?;
    if t.state == state::DEAD {
        return Err(ApiError::conflict("A dead trigger cannot be disabled."));
    }
    t.state = state::PAUSED.into();
    t.last_error = None;
    t.updated_at = now();
    triggers::store(&st)?.update_trigger(&t).await?;
    Ok(Json(t.to_read()))
}

async fn pin(State(st): State<AppState>, p: Principal, Path(id): Path<String>, body: Bytes) -> ApiResult<Json<Value>> {
    let m = parse_body(&body)?;
    reject_unknown(&m, &["flow_version_id"])?;
    if !m.contains_key("flow_version_id") {
        return Err(ApiError::unprocessable("flow_version_id is required (null unpins)"));
    }
    let mut t = owned_trigger(&st, &p, &id).await?;
    let v = opt_str(&m, "flow_version_id")?;
    if let Some(v) = &v {
        check_version(&st, &p, &t.flow_id, v).await?;
    }
    t.pinned_version_id = v;
    t.updated_at = now();
    triggers::store(&st)?.update_trigger(&t).await?;
    Ok(Json(t.to_read()))
}

#[derive(Deserialize)]
struct PageQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn list_events(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<PageQuery>) -> ApiResult<Json<Value>> {
    let (limit, offset) = page(q.limit, q.offset)?;
    let t = owned_trigger(&st, &p, &id).await?;
    let rows = triggers::store(&st)?.list_trigger_events(&t.id, limit, offset).await?;
    Ok(Json(Value::Array(rows.iter().map(TriggerEventRow::to_read).collect())))
}

async fn replay(State(st): State<AppState>, p: Principal, Path(id): Path<String>, body: Bytes) -> ApiResult<(StatusCode, Json<Value>)> {
    let m = parse_body(&body)?;
    reject_unknown(&m, &["event_id"])?;
    let event_id = opt_str(&m, "event_id")?.ok_or_else(|| ApiError::unprocessable("event_id is required"))?;
    let t = owned_trigger(&st, &p, &id).await?;
    let store = triggers::store(&st)?;
    let original = store.get_trigger_event(&t.id, &event_id).await?.ok_or_else(|| ApiError::not_found("Event not found"))?;
    let window = triggers::TriggerSettings::default().replay_window_days;
    let created = triggers::parse_ts(&original.created_at);
    if created.is_some_and(|c| c < Utc::now() - chrono::Duration::days(window)) {
        return Err(ApiError::conflict(format!("Events older than {window} days cannot be replayed.")));
    }
    let mut ev = TriggerEventRow::new(&t.id, &format!("replay:{}:{}", original.id, uuid::Uuid::new_v4()), original.payload.clone(), &now());
    ev.replay_of_event_id = Some(original.id.clone());
    let (row, _) = store.append_trigger_event(&ev).await?;
    Ok((StatusCode::ACCEPTED, Json(row.to_read())))
}

async fn test_trigger(State(st): State<AppState>, p: Principal, Path(id): Path<String>, body: Bytes) -> ApiResult<(StatusCode, Json<Value>)> {
    let m = parse_body(&body)?;
    reject_unknown(&m, &["payload"])?;
    let mut payload = match m.get("payload") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => return Err(ApiError::unprocessable("payload must be an object")),
    };
    let t = owned_trigger(&st, &p, &id).await?;
    if t.state == state::DEAD {
        return Err(ApiError::conflict("Trigger is dead and cannot be tested."));
    }
    payload.insert("test".into(), Value::Bool(true));
    let ev = TriggerEventRow::new(&t.id, &format!("test:{}", uuid::Uuid::new_v4()), Value::Object(payload), &now());
    let (row, _) = triggers::store(&st)?.append_trigger_event(&ev).await?;
    Ok((StatusCode::ACCEPTED, Json(row.to_read())))
}

fn ingress_read(st: &AppState, t: &TriggerRow) -> Value {
    let url = t.public_id.as_ref().map(|pid| format!("{}/api/v1/triggers/ingress/webhook/{pid}", st.config.base_url()));
    json!({"trigger_id": t.id, "public_id": t.public_id, "ingress_url": url, "has_signing_secret": t.signing_secret_encrypted.is_some()})
}

fn require_ingress_kind(t: &TriggerRow) -> ApiResult<()> {
    if t.kind != KIND_INBOUND_WEBHOOK {
        return Err(ApiError::conflict("Only inbound webhook triggers have an owner-managed signing secret."));
    }
    Ok(())
}

async fn get_ingress(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let t = owned_trigger(&st, &p, &id).await?;
    require_ingress_kind(&t)?;
    Ok(Json(ingress_read(&st, &t)))
}

/// Mint the ingress address (once) and a new signing secret (shown only in this response; the previous
/// secret stops verifying immediately).
async fn rotate_secret(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let mut t = owned_trigger(&st, &p, &id).await?;
    require_ingress_kind(&t)?;
    if t.public_id.is_none() {
        t.public_id = Some(crate::auth::random_token(24));
    }
    let secret = crate::auth::random_token(32);
    t.signing_secret_encrypted = Some(st.crypto.encrypt(&secret).map_err(|_| ApiError::internal("could not encrypt the signing secret"))?);
    t.updated_at = now();
    triggers::store(&st)?.update_trigger(&t).await?;
    let mut v = ingress_read(&st, &t);
    v["signing_secret"] = Value::String(secret);
    Ok(Json(v))
}

/// The one refusal every failed delivery gets.
fn refuse() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not found"}))).into_response()
}

fn valid_public_id(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Verify, deduplicate, record, answer 202. No flow runs here: the dispatcher runs it as the owner.
async fn receive_delivery(State(st): State<AppState>, Path((provider, public_id)): Path<(String, String)>, headers: HeaderMap, body: Body) -> Response {
    if provider != "webhook" || !valid_public_id(&public_id) {
        tracing::info!(reason = "unknown_provider", "trigger ingress refused");
        return refuse();
    }
    if headers.get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok()).is_some_and(|n| n > ingress::MAX_BODY_BYTES) {
        return refuse();
    }
    let Ok(body) = axum::body::to_bytes(body, ingress::MAX_BODY_BYTES).await else {
        tracing::info!(reason = "body_too_large", "trigger ingress refused");
        return refuse();
    };
    let Some(store) = st.store.triggers() else { return refuse() };
    let target = match store.find_trigger_by_public_id(&public_id).await {
        Ok(Some(t)) if t.kind == KIND_INBOUND_WEBHOOK => t,
        Ok(_) => {
            tracing::info!(reason = "unknown_trigger", "trigger ingress refused");
            return refuse();
        }
        Err(e) => {
            tracing::warn!("trigger ingress lookup failed: {e}");
            return refuse();
        }
    };
    if target.state != state::ACTIVE && target.state != state::PENDING {
        tracing::info!(reason = "trigger_not_accepting", trigger = %target.id, "trigger ingress refused");
        return refuse();
    }
    let secret = target.signing_secret_encrypted.as_deref().and_then(|s| st.crypto.decrypt(s).ok());
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let verified = match ingress::verify(secret.as_deref(), header, &body, Utc::now().timestamp()) {
        Ok(v) => v,
        Err(r) => {
            tracing::info!(reason = r.reason(), trigger = %target.id, "trigger ingress refused");
            return refuse();
        }
    };
    let payload = json!({"provider": "webhook", "delivery": Value::Object(verified.payload)});
    match store.append_trigger_event(&TriggerEventRow::new(&target.id, &verified.dedupe_key, payload, &now())).await {
        // 2xx for a duplicate too: an error would teach the caller to retry forever
        Ok((row, _created)) => (StatusCode::ACCEPTED, Json(json!({"event_id": row.id}))).into_response(),
        Err(e) => {
            tracing::warn!("trigger ingress could not record the delivery: {e}");
            ApiError::internal("could not record the delivery").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triggers::store::event_state;

    #[test]
    fn kind_pattern() {
        for ok in ["schedule", "inbound_webhook", "slack.message", "a1.b_2"] {
            assert!(valid_kind(ok), "{ok}");
        }
        for bad in ["", "Schedule", "1x", "a..b", "a.", "a b", "a-b"] {
            assert!(!valid_kind(bad), "{bad}");
        }
        assert!(valid_public_id("abcdEFGH_-12"));
        assert!(!valid_public_id("short"));
        assert!(!valid_public_id("has/slash/inside"));
    }

    #[test]
    fn event_states_are_langflows() {
        assert_eq!([event_state::PENDING, event_state::CLAIMED, event_state::DISPATCHED, event_state::COMPLETED, event_state::FAILED, event_state::DEAD], ["pending", "claimed", "dispatched", "completed", "failed", "dead"]);
    }
}
