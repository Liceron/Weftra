//! `/api/v1/variables`: the caller's global variables (encrypted at rest, credentials never returned).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::model::{Variable, VariableKind};
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/variables", get(list_variables).post(create_variable));
    let r = both(r, "/api/v1/variables/detections", post(detections));
    both(r, "/api/v1/variables/{id}", patch(update_variable).delete(delete_variable))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `VariableRead`: the value is only present for Generic variables.
fn read(st: &AppState, v: &Variable) -> Value {
    let value = match v.kind {
        VariableKind::Generic => st.crypto.decrypt(&v.value).ok().map(Value::String).unwrap_or(Value::Null),
        VariableKind::Credential => Value::Null,
    };
    json!({
        "id": v.id, "name": v.name, "type": v.kind.as_str(), "value": value, "has_value": !v.value.is_empty(),
        "default_fields": v.default_fields, "is_owner": true, "is_environment_managed": v.is_environment_managed,
        "created_at": v.created_at, "updated_at": v.updated_at,
    })
}

fn parse_kind(s: &str) -> ApiResult<VariableKind> {
    VariableKind::parse(s).ok_or_else(|| ApiError::unprocessable("type must be 'Generic' or 'Credential'"))
}

fn valid_name(n: &str) -> ApiResult<()> {
    if n.trim().is_empty() || n.len() > 255 {
        return Err(ApiError::unprocessable("variable name must be 1 to 255 characters"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct CreateVariable {
    name: String,
    value: String,
    #[serde(default = "generic", rename = "type")]
    kind: String,
    #[serde(default)]
    default_fields: Vec<String>,
}

fn generic() -> String {
    "Generic".into()
}

async fn list_variables(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(st.store.list_variables(&p.user_id).await?.iter().map(|v| read(&st, v)).collect()))
}

async fn create_variable(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<CreateVariable>) -> ApiResult<(StatusCode, Json<Value>)> {
    valid_name(&b.name)?;
    let kind = parse_kind(&b.kind)?;
    let enc = st.crypto.encrypt(&b.value).map_err(|_| ApiError::internal("could not encrypt the value"))?;
    let ts = now();
    let v = Variable {
        id: uuid::Uuid::new_v4().to_string(),
        name: b.name.trim().to_owned(),
        kind,
        value: enc,
        default_fields: b.default_fields,
        user_id: p.user_id,
        is_environment_managed: false,
        created_at: ts.clone(),
        updated_at: ts,
    };
    let v = st.store.create_variable(v).await?;
    Ok((StatusCode::CREATED, Json(read(&st, &v))))
}

#[derive(Deserialize)]
struct UpdateVariable {
    name: Option<String>,
    value: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    default_fields: Option<Vec<String>>,
}

async fn update_variable(State(st): State<AppState>, p: Principal, Path(id): Path<String>, ApiJson(b): ApiJson<UpdateVariable>) -> ApiResult<Json<Value>> {
    let mut v = st.store.get_variable(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Variable not found"))?;
    if v.is_environment_managed && (b.name.is_some() || b.value.is_some() || b.kind.is_some()) {
        return Err(ApiError::bad_request("This variable is managed through the server environment and cannot be changed"));
    }
    if let Some(n) = b.name {
        valid_name(&n)?;
        v.name = n.trim().to_owned();
    }
    if let Some(val) = b.value {
        v.value = st.crypto.encrypt(&val).map_err(|_| ApiError::internal("could not encrypt the value"))?;
    }
    if let Some(k) = b.kind {
        v.kind = parse_kind(&k)?;
    }
    if let Some(d) = b.default_fields {
        v.default_fields = d;
    }
    v.updated_at = now();
    let v = st.store.update_variable(v).await?;
    Ok(Json(read(&st, &v)))
}

#[derive(Deserialize)]
struct DetectBody {
    #[serde(default)]
    flow_version_ids: Vec<String>,
    /// Extension: the current drafts of these flows.
    #[serde(default)]
    flow_ids: Vec<String>,
}

/// Names referenced by `load_from_db` fields of the given flow versions (or flows) that exist among the
/// caller's variables, sorted.
async fn detections(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<DetectBody>) -> ApiResult<Json<Value>> {
    let mut referenced = std::collections::BTreeSet::new();
    for id in &b.flow_version_ids {
        let v = st.store.get_owned_flow_version(&p.user_id, id).await?.ok_or_else(|| ApiError::not_found(format!("Flow version {id} not found")))?;
        referenced.extend(v.data.as_ref().map(load_from_db_names).unwrap_or_default());
    }
    for id in &b.flow_ids {
        let f = st.store.get_flow(&p.user_id, id).await?.ok_or_else(|| ApiError::not_found(format!("Flow {id} not found")))?;
        referenced.extend(f.data.as_ref().map(load_from_db_names).unwrap_or_default());
    }
    let mine: std::collections::HashSet<String> = st.store.list_variables(&p.user_id).await?.into_iter().map(|v| v.name).collect();
    let names: Vec<String> = referenced.into_iter().filter(|n| mine.contains(n)).collect();
    Ok(Json(json!({"variables": names})))
}

/// Names referenced by `load_from_db` fields of a stored graph (string values only).
fn load_from_db_names(data: &Value) -> Vec<String> {
    let mut out = vec![];
    for n in data.get("nodes").and_then(Value::as_array).into_iter().flatten() {
        let Some(tpl) = n.pointer("/data/node/template").and_then(Value::as_object) else { continue };
        for f in tpl.values() {
            if f.get("load_from_db").and_then(Value::as_bool) == Some(true) {
                if let Some(s) = f.get("value").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.push(s.to_owned());
                }
            }
        }
    }
    out
}

async fn delete_variable(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let v = st.store.get_variable(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Variable not found"))?;
    if v.is_environment_managed {
        return Err(ApiError::bad_request("This variable is managed through the server environment and cannot be deleted"));
    }
    st.store.delete_variable(&p.user_id, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
