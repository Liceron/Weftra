//! `/api/v1/projects` (alias `/api/v1/folders`): folders holding flows.

use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::Principal;
use crate::extract::ApiJson;
use crate::error::{ApiError, ApiResult};
use crate::model::{Folder, FlowPatch, FlowQuery, FolderPatch, NewFolder};
use crate::routes::flows::{export_flow, import_flows, json_upload, page_of, stamp, zip_attachment};
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let mut r = axum::Router::new();
    for base in ["/api/v1/projects", "/api/v1/folders"] {
        r = both(r, base, get(list_projects).post(create_project));
        r = both(r, &format!("{base}/upload"), post(upload_project));
        r = both(r, &format!("{base}/download/{{project_id}}"), get(download_project));
        r = both(r, &format!("{base}/{{project_id}}"), get(get_project).patch(patch_project).delete(delete_project));
    }
    r
}

fn folder_json(f: &Folder) -> Value {
    json!({"id": f.id, "name": f.name, "description": f.description, "parent_id": f.parent_id, "auth_settings": f.auth_settings})
}

async fn list_projects(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(st.store.list_folders(&p.user_id).await?.iter().map(folder_json).collect()))
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(flatten)]
    folder: NewFolder,
    #[serde(default)]
    flows_list: Vec<String>,
    #[serde(default)]
    components_list: Vec<String>,
}

async fn move_flows(st: &AppState, user_id: &str, folder_id: &str, ids: impl IntoIterator<Item = String>) -> ApiResult<()> {
    for id in ids {
        let patch = FlowPatch { folder_id: Some(Some(folder_id.to_owned())), ..FlowPatch::default() };
        st.store.update_flow(user_id, &id, patch).await?;
    }
    Ok(())
}

async fn create_project(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<CreateBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let f = st.store.create_folder(&p.user_id, b.folder, false).await?;
    move_flows(&st, &p.user_id, &f.id, b.flows_list.into_iter().chain(b.components_list)).await?;
    Ok((StatusCode::CREATED, Json(folder_json(&f))))
}

#[derive(Debug, Deserialize, Default)]
struct GetQuery {
    page: Option<i64>,
    size: Option<i64>,
    is_component: Option<bool>,
    is_flow: Option<bool>,
    search: Option<String>,
}

async fn get_project(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<GetQuery>) -> ApiResult<Json<Value>> {
    let folder = st.store.get_folder(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Project not found"))?;
    let paginated = q.page.is_some() || q.size.is_some();
    let page = q.page.unwrap_or(1).max(1);
    let size = q.size.unwrap_or(50).clamp(1, 1000);
    let fq = FlowQuery {
        user_id: Some(p.user_id.clone()),
        folder_id: Some(id),
        components_only: q.is_component == Some(true) && q.is_flow != Some(true),
        flows_only: q.is_flow == Some(true) && q.is_component != Some(true),
        search: q.search,
        offset: if paginated { (page - 1) * size } else { 0 },
        limit: paginated.then_some(size),
        mcp_enabled: None,
    };
    let (flows, total) = st.store.list_flows(&fq).await?;
    let items: Vec<Value> = flows.iter().map(|f| serde_json::to_value(f).unwrap_or(Value::Null)).collect();
    Ok(Json(if paginated {
        json!({"folder": folder_json(&folder), "flows": page_of(items, total, page, size)})
    } else {
        let mut v = folder_json(&folder);
        v["flows"] = Value::Array(items);
        v
    }))
}

#[derive(Deserialize)]
struct PatchBody {
    #[serde(flatten)]
    folder: FolderPatch,
    /// Flow ids moved into this project.
    #[serde(default)]
    flows: Vec<String>,
    /// Component ids moved into this project.
    #[serde(default)]
    components: Vec<String>,
}

async fn patch_project(State(st): State<AppState>, p: Principal, Path(id): Path<String>, ApiJson(b): ApiJson<PatchBody>) -> ApiResult<Json<Value>> {
    let f = st.store.update_folder(&p.user_id, &id, b.folder).await?;
    move_flows(&st, &p.user_id, &id, b.flows.into_iter().chain(b.components)).await?;
    Ok(Json(folder_json(&f)))
}

async fn delete_project(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let f = st.store.get_folder(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Project not found"))?;
    if f.is_personal {
        return Err(ApiError::bad_request("The default project cannot be deleted"));
    }
    st.flush_telemetry().await;
    st.store.delete_folder(&p.user_id, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A ZIP of the project's flows (`<timestamp>_<project>_flows.zip`).
async fn download_project(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Response> {
    let f = st.store.get_folder(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Project not found"))?;
    let (flows, _) = st.store.list_flows(&FlowQuery { user_id: Some(p.user_id.clone()), folder_id: Some(id), ..FlowQuery::default() }).await?;
    let entries: Vec<(String, Value)> = flows.iter().map(|fl| (fl.name.clone(), export_flow(fl))).collect();
    let name = format!("{}_{}_flows.zip", stamp(), crate::ziputil::sanitize(&f.name).replace(' ', "_"));
    Ok(zip_attachment(&name, crate::ziputil::write_flows(&entries)?))
}

/// `20260101_120000_My_project_flows.zip` -> `My project`.
fn project_name_from_file(file: &str) -> String {
    let stem = file.rsplit(['/', '\\']).next().unwrap_or(file);
    let stem = stem.strip_suffix(".zip").or_else(|| stem.strip_suffix(".json")).unwrap_or(stem);
    let stem = stem.strip_suffix("_flows").unwrap_or(stem);
    let parts: Vec<&str> = stem.splitn(3, '_').collect();
    let rest = match parts.as_slice() {
        [d, t, rest] if d.len() == 8 && t.len() == 6 && d.chars().chain(t.chars()).all(|c| c.is_ascii_digit()) => rest,
        _ => stem,
    };
    rest.replace('_', " ")
}

async fn upload_project(State(st): State<AppState>, p: Principal, mp: Multipart) -> ApiResult<(StatusCode, Json<Vec<crate::model::Flow>>)> {
    let upload = json_upload(mp).await?;
    // a JSON project export names itself; a ZIP is named after the file (Langflow's download name minus stamp/suffix)
    let from_file = upload.filename.as_deref().map(project_name_from_file);
    let payload = if upload.zipped { json!({"flows": upload.docs}) } else { upload.docs.into_iter().next().unwrap_or(Value::Null) };
    let base = payload.get("folder_name").and_then(Value::as_str).map(str::to_owned).or(from_file).unwrap_or_else(|| "Imported project".into()).trim().to_owned();
    let base = if base.is_empty() { "Imported project".to_owned() } else { base };
    let description = payload.get("folder_description").and_then(Value::as_str).map(str::to_owned);
    let mut name = base.clone();
    let mut n = 1;
    let folder = loop {
        match st.store.create_folder(&p.user_id, NewFolder { name: name.clone(), description: description.clone(), ..NewFolder::default() }, false).await {
            Ok(f) => break f,
            Err(crate::store::StoreError::Conflict(_)) => {
                name = format!("{base} ({n})");
                n += 1;
            }
            Err(e) => return Err(e.into()),
        }
    };
    let flows = import_flows(&st, &p.user_id, payload, Some(folder.id)).await?;
    Ok((StatusCode::CREATED, Json(flows)))
}
