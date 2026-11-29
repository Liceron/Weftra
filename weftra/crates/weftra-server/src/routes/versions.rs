//! Flow versions and edit conflicts (Langflow's `flow_version.py` and `flow_conflict_routes.py`).
//!
//! Each flow has one owner (no sharing), so the "last writer" of a flow is always its owner.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::model::{Flow, FlowPatch, FlowVersion, NewFlow};
use crate::routes::both;
use crate::state::AppState;
use crate::store::StoreError;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/flows/{flow_id}/versions", get(list_versions).post(create_version));
    let r = both(r, "/api/v1/flows/{flow_id}/versions/{version_id}", get(get_version).delete(delete_version));
    let r = both(r, "/api/v1/flows/{flow_id}/versions/{version_id}/activate", post(activate_version));
    let r = both(r, "/api/v1/flows/{flow_id}/version-state", get(version_state));
    let r = both(r, "/api/v1/flows/{flow_id}/fork", post(fork));
    both(r, "/api/v1/flows/{flow_id}/overwrite", post(overwrite))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn owned(st: &AppState, p: &Principal, id: &str) -> ApiResult<Flow> {
    st.store.get_flow(&p.user_id, id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))
}

/// `FlowVersionRead` (without `data`).
fn read(v: &FlowVersion, username: &str) -> Value {
    json!({
        "id": v.id, "flow_id": v.flow_id, "user_id": v.user_id, "version_number": v.version_number, "description": v.description,
        "retained": v.retained, "retained_reason": v.retained_reason, "created_at": v.created_at, "username": username,
    })
}

async fn snapshot(st: &AppState, user_id: &str, flow_id: &str, data: Option<Value>, description: Option<String>) -> ApiResult<FlowVersion> {
    let v = FlowVersion {
        id: uuid::Uuid::new_v4().to_string(),
        flow_id: flow_id.to_owned(),
        user_id: user_id.to_owned(),
        data,
        version_number: 0,
        description,
        retained: false,
        retained_reason: None,
        created_at: now(),
    };
    Ok(st.store.create_flow_version(v, st.config.max_flow_versions).await?)
}

async fn list_versions(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>) -> ApiResult<Json<Value>> {
    owned(&st, &p, &flow_id).await?;
    let entries: Vec<Value> = st.store.list_flow_versions(&flow_id).await?.iter().map(|v| read(v, &p.username)).collect();
    Ok(Json(json!({"entries": entries, "max_entries": st.config.max_flow_versions})))
}

#[derive(Deserialize, Default)]
struct CreateBody {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    data: Option<Value>,
}

async fn create_version(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>, body: Bytes) -> ApiResult<(StatusCode, Json<Value>)> {
    let flow = owned(&st, &p, &flow_id).await?;
    let b: CreateBody = crate::extract::optional_json(&body)?;
    if b.data.as_ref().is_some_and(|d| !d.is_object()) {
        return Err(ApiError::unprocessable("data must be a JSON object"));
    }
    let v = snapshot(&st, &p.user_id, &flow.id, b.data.or(flow.data), b.description).await?;
    Ok((StatusCode::CREATED, Json(read(&v, &p.username))))
}

async fn version_of(st: &AppState, p: &Principal, flow_id: &str, version_id: &str) -> ApiResult<FlowVersion> {
    owned(st, p, flow_id).await?;
    st.store.get_flow_version(flow_id, version_id).await?.ok_or_else(|| ApiError::not_found("Version not found"))
}

async fn get_version(State(st): State<AppState>, p: Principal, Path((flow_id, version_id)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let v = version_of(&st, &p, &flow_id, &version_id).await?;
    let mut out = read(&v, &p.username);
    out["data"] = v.data.unwrap_or(Value::Null);
    Ok(Json(out))
}

async fn delete_version(State(st): State<AppState>, p: Principal, Path((flow_id, version_id)): Path<(String, String)>) -> ApiResult<StatusCode> {
    version_of(&st, &p, &flow_id, &version_id).await?;
    st.store.delete_flow_version(&flow_id, &version_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn if_match(headers: &HeaderMap) -> Option<String> {
    headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(|t| t.trim().trim_matches('"').to_owned())
}

fn check_token(headers: &HeaderMap, flow: &Flow) -> ApiResult<()> {
    match if_match(headers) {
        Some(t) if t != flow.version_token => Err(ApiError::new(StatusCode::PRECONDITION_FAILED, "flow was modified by someone else (version_token mismatch)")),
        _ => Ok(()),
    }
}

#[derive(Deserialize)]
struct ActivateQuery {
    #[serde(default = "yes")]
    save_draft: bool,
}

fn yes() -> bool {
    true
}

async fn activate_version(State(st): State<AppState>, p: Principal, Path((flow_id, version_id)): Path<(String, String)>, Query(q): Query<ActivateQuery>, headers: HeaderMap) -> ApiResult<Json<Flow>> {
    let flow = owned(&st, &p, &flow_id).await?;
    check_token(&headers, &flow)?;
    let v = st.store.get_flow_version(&flow_id, &version_id).await?.ok_or_else(|| ApiError::not_found("Version not found"))?;
    let Some(data) = v.data.filter(|d| !d.is_null()) else {
        return Err(ApiError::bad_request("Cannot activate a version with no data"));
    };
    if q.save_draft {
        snapshot(&st, &p.user_id, &flow.id, flow.data.clone(), Some(format!("Draft saved before activating version {}", v.version_number))).await?;
    }
    let patch = FlowPatch { data: Some(Some(data)), ..FlowPatch::default() };
    let f = st.store.update_flow(&p.user_id, &flow_id, patch).await?;
    crate::triggers::reconcile_flow(&st, &f).await;
    Ok(Json(f))
}

async fn version_state(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>) -> ApiResult<Json<Value>> {
    let flow = owned(&st, &p, &flow_id).await?;
    Ok(Json(json!({"version_token": flow.version_token, "last_modified_by": flow.user_id, "last_modified_by_username": p.username, "updated_at": flow.updated_at})))
}

#[derive(Deserialize, Default)]
struct ForkBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    data: Option<Value>,
}

/// A copy owned by the caller; `data` (the caller's unsaved graph) replaces the stored one.
async fn fork(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>, body: Bytes) -> ApiResult<(StatusCode, Json<Flow>)> {
    let src = owned(&st, &p, &flow_id).await?;
    let b: ForkBody = crate::extract::optional_json(&body)?;
    if b.data.as_ref().is_some_and(|d| !d.is_object()) {
        return Err(ApiError::unprocessable("data must be a JSON object"));
    }
    let mut new = NewFlow::named(&b.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| format!("{} (fork)", src.name)));
    new.description = src.description.clone();
    new.data = b.data.or(src.data.clone());
    new.folder_id = src.folder_id.clone();
    new.tags = Some(src.tags.clone());
    new.icon = src.icon.clone();
    new.icon_bg_color = src.icon_bg_color.clone();
    new.gradient = src.gradient.clone();
    new.flow_type = src.flow_type.clone();
    match st.store.create_flow(&p.user_id, new).await {
        Ok(f) => {
            crate::triggers::reconcile_flow(&st, &f).await;
            Ok((StatusCode::CREATED, Json(f)))
        }
        Err(StoreError::Conflict(_)) => Err(ApiError::conflict("Another copy took that name first. Try duplicating again.")),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
struct OverwriteBody {
    data: Value,
}

/// Replace the stored graph after reviewing the conflict: `If-Match` is required (428) and must be the
/// current token (409); the replaced graph is archived as a version first.
async fn overwrite(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>, headers: HeaderMap, ApiJson(b): ApiJson<OverwriteBody>) -> ApiResult<Json<Flow>> {
    let flow = owned(&st, &p, &flow_id).await?;
    let Some(token) = if_match(&headers) else {
        return Err(ApiError::new(StatusCode::PRECONDITION_REQUIRED, "If-Match with the reviewed version_token is required"));
    };
    if token != flow.version_token {
        return Err(ApiError::conflict("The flow changed again since the conflict was reviewed"));
    }
    if !b.data.is_object() {
        return Err(ApiError::unprocessable("data must be a JSON object"));
    }
    snapshot(&st, &flow.user_id, &flow.id, flow.data.clone(), Some("Replaced by overwrite".into())).await?;
    let patch = FlowPatch { data: Some(Some(b.data)), ..FlowPatch::default() };
    let f = st.store.update_flow(&p.user_id, &flow_id, patch).await?;
    crate::triggers::reconcile_flow(&st, &f).await;
    Ok(Json(f))
}
