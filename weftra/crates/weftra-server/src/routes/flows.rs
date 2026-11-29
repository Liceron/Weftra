//! `/api/v1/flows`: CRUD, batch, upload (import) and download (export).

use axum::body::Bytes;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use weftra_core::wire::{parse_import, ImportItem};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::extract::ApiJson;
use crate::error::{ApiError, ApiResult};
use crate::model::{Flow, FlowPatch, FlowQuery, NewFlow};
use crate::routes::both;
use crate::state::AppState;
use crate::store::StoreError;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/flows", get(list_flows).post(create_flow).delete(delete_many));
    let r = both(r, "/api/v1/flows/batch", post(create_batch));
    let r = both(r, "/api/v1/flows/upload", post(upload_flows));
    let r = both(r, "/api/v1/flows/download", post(download_flows));
    let r = both(r, "/api/v1/flows/public_flow/{flow_id}", get(read_public_flow));
    both(r, "/api/v1/flows/{flow_id}", get(get_flow).patch(patch_flow).put(patch_flow).delete(delete_flow))
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct ListQuery {
    get_all: Option<bool>,
    #[serde(default)]
    components_only: bool,
    #[serde(default)]
    header_flows: bool,
    folder_id: Option<String>,
    search: Option<String>,
    page: Option<i64>,
    size: Option<i64>,
}

/// `{items, total, page, size, pages}`.
pub(crate) fn page_of(items: Vec<Value>, total: i64, page: i64, size: i64) -> Value {
    let pages = if size > 0 { (total + size - 1) / size } else { 0 };
    json!({"items": items, "total": total, "page": page, "size": size, "pages": pages})
}

fn header_form(f: &Flow) -> Value {
    let mut v = serde_json::to_value(f).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        m.remove("data");
    }
    v
}

async fn list_flows(State(st): State<AppState>, p: Principal, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    let paginated = q.get_all.map(|g| !g).unwrap_or(q.page.is_some() || q.size.is_some());
    let page = q.page.unwrap_or(1).max(1);
    let size = q.size.unwrap_or(50).clamp(1, 1000);
    let fq = FlowQuery {
        user_id: Some(p.user_id.clone()),
        folder_id: q.folder_id.clone(),
        components_only: q.components_only,
        flows_only: false,
        search: q.search.clone(),
        offset: if paginated { (page - 1) * size } else { 0 },
        limit: paginated.then_some(size),
        mcp_enabled: None,
    };
    let (flows, total) = st.store.list_flows(&fq).await?;
    let items: Vec<Value> = flows.iter().map(|f| if q.header_flows { header_form(f) } else { serde_json::to_value(f).unwrap_or(Value::Null) }).collect();
    Ok(Json(if paginated { page_of(items, total, page, size) } else { Value::Array(items) }))
}

fn validate_body(data: &Option<Value>) -> ApiResult<()> {
    match data {
        None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(ApiError::unprocessable("flow data must be a JSON object")),
    }
}

async fn create_flow(State(st): State<AppState>, p: Principal, ApiJson(new): ApiJson<NewFlow>) -> ApiResult<(StatusCode, Json<Flow>)> {
    validate_body(&new.data)?;
    let f = st.store.create_flow(&p.user_id, new).await?;
    crate::triggers::reconcile_flow(&st, &f).await;
    Ok((StatusCode::CREATED, Json(f)))
}

#[derive(Deserialize)]
struct BatchBody {
    flows: Vec<NewFlow>,
}

async fn create_batch(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<BatchBody>) -> ApiResult<(StatusCode, Json<Vec<Flow>>)> {
    let mut out = Vec::new();
    for n in b.flows {
        validate_body(&n.data)?;
        let f = st.store.create_flow(&p.user_id, n).await?;
        crate::triggers::reconcile_flow(&st, &f).await;
        out.push(f);
    }
    Ok((StatusCode::CREATED, Json(out)))
}

async fn get_flow(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Flow>> {
    st.store.get_flow(&p.user_id, &id).await?.map(Json).ok_or_else(|| ApiError::not_found("Flow not found"))
}

/// `GET /api/v1/flows/public_flow/{flow_id}` (no authentication): a PUBLIC flow for the shareable
/// playground. Missing and non-public flows are both 404 "Flow not found", so the route does not reveal
/// which private ids exist. The answer is an allow-list without owner fields (`user_id`, `folder_id`,
/// `version_token`), the stored values of secret fields (`password: true`) are blanked, and
/// `public_access` tells the page what an anonymous visitor may do.
async fn read_public_flow(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let f = st.store.get_flow_global(&id).await?.filter(|f| f.access_type == "PUBLIC").ok_or_else(|| ApiError::not_found("Flow not found"))?;
    Ok(Json(public_flow_view(&f)))
}

/// The anonymous view of a PUBLIC flow (see [`read_public_flow`]).
pub(crate) fn public_flow_view(f: &Flow) -> Value {
    let mut data = f.data.clone();
    if let Some(d) = data.as_mut() {
        strip_secret_values(d);
    }
    json!({
        "id": f.id, "name": f.name, "description": f.description, "data": data, "is_component": f.is_component,
        "updated_at": f.updated_at, "endpoint_name": f.endpoint_name, "tags": f.tags, "icon": f.icon,
        "icon_bg_color": f.icon_bg_color, "gradient": f.gradient, "access_type": f.access_type, "flow_type": f.flow_type,
        "public_access": {"can_read": true, "can_execute": true},
    })
}

/// Blank the `value` of every object marked `password: true`, at any depth (template fields of grouped
/// nodes sit inside nested flows), so a shared flow never hands its owner's stored secrets to visitors.
pub(crate) fn strip_secret_values(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if m.get("password").and_then(Value::as_bool) == Some(true) && m.contains_key("value") {
                m.insert("value".into(), Value::String(String::new()));
            }
            for child in m.values_mut() {
                strip_secret_values(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_secret_values),
        _ => {}
    }
}

async fn patch_flow(State(st): State<AppState>, p: Principal, Path(id): Path<String>, headers: HeaderMap, ApiJson(patch): ApiJson<FlowPatch>) -> ApiResult<Json<Flow>> {
    if let Some(Some(d)) = &patch.data {
        if !d.is_object() {
            return Err(ApiError::unprocessable("flow data must be a JSON object"));
        }
    }
    if let Some(tag) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) {
        let current = st.store.get_flow(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
        if tag.trim_matches('"') != current.version_token {
            return Err(ApiError::new(StatusCode::PRECONDITION_FAILED, "flow was modified by someone else (version_token mismatch)"));
        }
    }
    let f = st.store.update_flow(&p.user_id, &id, patch).await?;
    st.flow_cache.forget(&id);
    crate::triggers::reconcile_flow(&st, &f).await;
    Ok(Json(f))
}

async fn delete_flow(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    // queued trace rows of the flow land before its traces are deleted
    st.flush_telemetry().await;
    st.flow_cache.forget(&id);
    if st.store.delete_flow(&p.user_id, &id).await? {
        Ok(Json(json!({"message": "Flow deleted successfully"})))
    } else {
        Err(ApiError::not_found("Flow not found"))
    }
}

async fn delete_many(State(st): State<AppState>, p: Principal, ApiJson(ids): ApiJson<Vec<String>>) -> ApiResult<Json<Value>> {
    let mut n = 0;
    st.flush_telemetry().await;
    for id in ids {
        st.flow_cache.forget(&id);
        if st.store.delete_flow(&p.user_id, &id).await? {
            n += 1;
        }
    }
    Ok(Json(json!({"deleted": n})))
}

/// The portable export of a flow (what `upload` accepts again).
pub(crate) fn export_flow(f: &Flow) -> Value {
    json!({
        "id": f.id, "name": f.name, "description": f.description, "data": f.data, "is_component": f.is_component,
        "endpoint_name": f.endpoint_name, "tags": f.tags, "webhook": f.webhook, "mcp_enabled": f.mcp_enabled, "locked": f.locked,
        "icon": f.icon, "icon_bg_color": f.icon_bg_color, "gradient": f.gradient, "action_name": f.action_name,
        "action_description": f.action_description, "access_type": f.access_type, "flow_type": f.flow_type, "updated_at": f.updated_at,
        "a2a_enabled": f.a2a_enabled, "a2a_card_overrides": f.a2a_card_overrides,
    })
}

fn attachment(filename: &str, body: Value) -> Response {
    let mut r = (StatusCode::OK, Json(body)).into_response();
    let safe: String = filename.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ')).collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

/// `Content-Disposition: attachment` ZIP response.
pub(crate) fn zip_attachment(filename: &str, bytes: Vec<u8>) -> Response {
    let mut r = (StatusCode::OK, bytes).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-zip-compressed"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

/// `YYYYmmdd_HHMMSS` (UTC) prefix of download file names.
pub(crate) fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string()
}

/// One flow: its JSON document; several: a ZIP with one `<name>.json` per flow.
async fn download_flows(State(st): State<AppState>, p: Principal, ApiJson(ids): ApiJson<Vec<String>>) -> ApiResult<Response> {
    let mut flows = Vec::new();
    for id in &ids {
        if let Some(f) = st.store.get_flow(&p.user_id, id).await? {
            flows.push(f);
        }
    }
    match flows.len() {
        0 => Err(ApiError::not_found("No flows found.")),
        1 => Ok(attachment(&format!("{}.json", flows[0].name), export_flow(&flows[0]))),
        _ => {
            let entries: Vec<(String, Value)> = flows.iter().map(|f| (f.name.clone(), export_flow(f))).collect();
            Ok(zip_attachment(&format!("{}_langflow_flows.zip", stamp()), crate::ziputil::write_flows(&entries)?))
        }
    }
}

pub(crate) fn str_field(m: &Map<String, Value>, k: &str) -> Option<String> {
    m.get(k).and_then(Value::as_str).map(str::to_owned)
}

/// Create flows from any import payload understood by `parse_import`.
pub(crate) async fn import_flows(st: &AppState, user_id: &str, payload: Value, folder_id: Option<String>) -> ApiResult<Vec<Flow>> {
    let items = parse_import(payload).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let mut out = Vec::new();
    for item in items {
        let new = match item {
            ImportItem::Flow(doc) => {
                let extra = &doc.extra;
                NewFlow {
                    name: doc.name.as_str().unwrap_or("Untitled flow").to_owned(),
                    description: doc.description.as_str().map(str::to_owned),
                    data: Some(serde_json::to_value(&doc.data).map_err(|e| ApiError::unprocessable(e.to_string()))?),
                    is_component: doc.is_component.get().copied(),
                    endpoint_name: doc.endpoint_name.as_str().map(str::to_owned),
                    tags: doc.tags.get().cloned(),
                    folder_id: folder_id.clone(),
                    webhook: extra.get("webhook").and_then(Value::as_bool),
                    locked: doc.locked.get().copied(),
                    mcp_enabled: extra.get("mcp_enabled").and_then(Value::as_bool),
                    access_type: extra.get("access_type").and_then(Value::as_str).filter(|a| matches!(*a, "PRIVATE" | "PUBLIC")).unwrap_or("PRIVATE").to_owned(),
                    flow_type: extra.get("flow_type").and_then(Value::as_str).unwrap_or("workflow").to_owned(),
                    icon: extra.get("icon").and_then(Value::as_str).map(str::to_owned),
                    icon_bg_color: extra.get("icon_bg_color").and_then(Value::as_str).map(str::to_owned),
                    gradient: extra.get("gradient").and_then(Value::as_str).map(str::to_owned),
                    action_name: extra.get("action_name").and_then(Value::as_str).map(str::to_owned),
                    action_description: extra.get("action_description").and_then(Value::as_str).map(str::to_owned),
                    a2a_enabled: extra.get("a2a_enabled").and_then(Value::as_bool),
                    a2a_card_overrides: extra.get("a2a_card_overrides").filter(|v| v.is_object()).cloned(),
                    id: None,
                }
            }
            ImportItem::Component(v) => {
                let m = v.as_object().cloned().unwrap_or_default();
                let mut n = NewFlow::named(&str_field(&m, "name").unwrap_or_else(|| "Untitled component".into()));
                n.description = str_field(&m, "description");
                n.data = m.get("data").cloned();
                n.is_component = Some(true);
                n.folder_id = folder_id.clone();
                n
            }
        };
        validate_body(&new.data)?;
        let created = match st.store.create_flow(user_id, new.clone()).await {
            Ok(f) => f,
            // an endpoint name already used on this server is dropped rather than failing the whole import
            Err(StoreError::Conflict(_)) if new.endpoint_name.is_some() => {
                let mut again = new;
                again.endpoint_name = None;
                st.store.create_flow(user_id, again).await?
            }
            Err(e) => return Err(e.into()),
        };
        crate::triggers::reconcile_flow(st, &created).await;
        out.push(created);
    }
    Ok(out)
}

/// An uploaded `file` part: its file name and the JSON documents it holds (one, or every `*.json` of a
/// ZIP archive, detected by magic bytes).
pub(crate) struct Upload {
    /// Client file name.
    pub filename: Option<String>,
    /// Parsed documents.
    pub docs: Vec<Value>,
    /// The file was a ZIP archive.
    pub zipped: bool,
}

/// Read the `file` part of a multipart body.
pub(crate) async fn json_upload(mut mp: Multipart) -> ApiResult<Upload> {
    while let Some(field) = mp.next_field().await.map_err(|e| ApiError::bad_request(e.to_string()))? {
        if field.name() == Some("file") {
            let filename = field.file_name().map(str::to_owned);
            let bytes: Bytes = field.bytes().await.map_err(|e| ApiError::bad_request(e.to_string()))?;
            if crate::ziputil::is_zip(&bytes) {
                return Ok(Upload { filename, docs: crate::ziputil::read_json_entries(&bytes)?, zipped: true });
            }
            let doc = serde_json::from_slice(&bytes).map_err(|e| ApiError::unprocessable(format!("uploaded file is not valid JSON: {e}")))?;
            return Ok(Upload { filename, docs: vec![doc], zipped: false });
        }
    }
    Err(ApiError::unprocessable("multipart field 'file' is required"))
}

#[derive(Deserialize)]
struct UploadQuery {
    folder_id: Option<String>,
}

async fn upload_flows(State(st): State<AppState>, p: Principal, Query(q): Query<UploadQuery>, mp: Multipart) -> ApiResult<(StatusCode, Json<Vec<Flow>>)> {
    let upload = json_upload(mp).await?;
    let mut flows = vec![];
    for doc in upload.docs {
        flows.extend(import_flows(&st, &p.user_id, doc, q.folder_id.clone()).await?);
    }
    Ok((StatusCode::CREATED, Json(flows)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_values_are_blanked_at_any_depth() {
        let mut v = json!({"nodes": [
            {"data": {"node": {"template": {
                "api_key": {"type": "str", "password": true, "value": "sk-owner"},
                "model": {"type": "str", "password": false, "value": "gpt"},
                "code": {"type": "code", "value": "x"}
            }}}},
            {"data": {"node": {"flow": {"data": {"nodes": [
                {"data": {"node": {"template": {"token": {"password": true, "value": {"nested": "secret"}}}}}}
            ]}}}}}
        ]});
        strip_secret_values(&mut v);
        let t = &v["nodes"][0]["data"]["node"]["template"];
        assert_eq!(t["api_key"]["value"], "");
        assert_eq!(t["api_key"]["password"], true, "only the value changes");
        assert_eq!(t["model"]["value"], "gpt");
        assert_eq!(t["code"]["value"], "x");
        assert_eq!(v["nodes"][1]["data"]["node"]["flow"]["data"]["nodes"][0]["data"]["node"]["template"]["token"]["value"], "");
    }

    #[test]
    fn a_password_flag_without_a_value_is_left_alone() {
        let mut v = json!({"password": true, "display_name": "Key"});
        strip_secret_values(&mut v);
        assert_eq!(v, json!({"password": true, "display_name": "Key"}));
    }
}
