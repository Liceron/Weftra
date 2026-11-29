//! Files: `/api/v2/files` (user files with metadata) and `/api/v1/files` (per-flow files on disk).

use std::path::PathBuf;

use axum::extract::{Multipart, Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::model::FileRecord;
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v2/files", get(list_files).post(upload_file).delete(delete_all));
    let r = both(r, "/api/v2/files/batch", post(download_batch).delete(delete_batch));
    let r = both(r, "/api/v1/files/profile_pictures/list", get(list_profile_pictures));
    let r = both(r, "/api/v1/files/profile_pictures/{folder}/{file}", get(profile_picture));
    let r = both(r, "/api/v2/files/{id}", get(download_file).put(rename_file).delete(delete_file));
    let r = both(r, "/api/v1/files/upload/{flow_id}", post(upload_flow_file));
    let r = both(r, "/api/v1/files/list/{flow_id}", get(list_flow_files));
    let r = both(r, "/api/v1/files/download/{flow_id}/{file_name}", get(download_flow_file));
    let r = both(r, "/api/v1/files/images/{flow_id}/{file_name}", get(image_flow_file));
    both(r, "/api/v1/files/delete/{flow_id}/{file_name}", axum::routing::delete(delete_flow_file))
}

/// The last path segment of a client-supplied name, or `None` when it is unusable.
pub(crate) fn sanitize_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next()?.trim();
    if base.is_empty() || base == "." || base == ".." || base.len() > 255 || base.chars().any(char::is_control) {
        return None;
    }
    Some(base.to_owned())
}

/// `name (n).ext` candidates for de-duplication.
fn numbered(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

async fn read_file_part(mut mp: Multipart) -> ApiResult<(String, axum::body::Bytes)> {
    while let Some(field) = mp.next_field().await.map_err(|e| ApiError::bad_request(e.to_string()))? {
        if field.name() == Some("file") {
            let name = field.file_name().and_then(sanitize_name).ok_or_else(|| ApiError::unprocessable("the 'file' part needs a usable file name"))?;
            let bytes = field.bytes().await.map_err(|e| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()))?;
            return Ok((name, bytes));
        }
    }
    Err(ApiError::unprocessable("multipart field 'file' is required"))
}

pub(crate) fn user_dir(st: &AppState) -> PathBuf {
    st.config.files_dir.join("v2")
}

async fn upload_file(State(st): State<AppState>, p: Principal, mp: Multipart) -> ApiResult<(StatusCode, Json<FileRecord>)> {
    let (name, bytes) = read_file_part(mp).await?;
    Ok((StatusCode::CREATED, Json(store_user_file(&st, &p.user_id, &name, &bytes).await?)))
}

/// Store `bytes` as a new v2 file of `user_id` (a taken name gets ` (n)`).
pub(crate) async fn store_user_file(st: &AppState, user_id: &str, name: &str, bytes: &[u8]) -> ApiResult<FileRecord> {
    let name = sanitize_name(name).ok_or_else(|| ApiError::unprocessable("invalid file name"))?;
    if bytes.len() > st.config.max_upload_bytes {
        return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "the file exceeds the upload size limit"));
    }
    let existing: Vec<String> = st.store.list_files(user_id).await?.into_iter().map(|f| f.name).collect();
    let mut final_name = name.clone();
    let mut n = 1;
    while existing.contains(&final_name) {
        final_name = numbered(&name, n);
        n += 1;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let dir = user_dir(st);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| ApiError::internal(format!("cannot create the files directory: {e}")))?;
    // Keep the extension in the stored name: components detect the file type from it.
    let stored = match std::path::Path::new(&final_name).extension().and_then(|e| e.to_str()).filter(|e| !e.is_empty() && e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric())) {
        Some(ext) => format!("{id}.{}", ext.to_ascii_lowercase()),
        None => id.clone(),
    };
    tokio::fs::write(dir.join(&stored), bytes).await.map_err(|e| ApiError::internal(format!("cannot store the file: {e}")))?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rec = FileRecord { id: id.clone(), name: final_name, path: format!("v2/{stored}"), size: bytes.len() as i64, provider: Some("local".into()), created_at: now.clone(), updated_at: now, user_id: user_id.to_owned() };
    match st.store.add_file(rec).await {
        Ok(r) => Ok(r),
        Err(e) => {
            let _ = tokio::fs::remove_file(dir.join(&stored)).await;
            Err(e.into())
        }
    }
}

async fn list_files(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Vec<FileRecord>>> {
    Ok(Json(st.store.list_files(&p.user_id).await?))
}

fn attachment_headers(resp: &mut Response, name: &str, content_type: &'static str) {
    let safe: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | ';')).collect();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // non-ASCII names are percent-encoded per RFC 5987
    let value = if safe.is_ascii() {
        format!("attachment; filename=\"{safe}\"")
    } else {
        format!("attachment; filename*=UTF-8''{}", percent_encode(&safe))
    };
    if let Ok(v) = HeaderValue::from_str(&value) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
}

fn percent_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn download_file(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Response> {
    let rec = st.store.get_file(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("File not found"))?;
    let bytes = tokio::fs::read(st.config.files_dir.join(&rec.path)).await.map_err(|_| ApiError::not_found("File content not found"))?;
    let mut resp = bytes.into_response();
    attachment_headers(&mut resp, &rec.name, "application/octet-stream");
    Ok(resp)
}

#[derive(Deserialize)]
struct RenameQuery {
    name: String,
}

async fn rename_file(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<RenameQuery>) -> ApiResult<Json<FileRecord>> {
    let name = sanitize_name(&q.name).ok_or_else(|| ApiError::unprocessable("invalid file name"))?;
    Ok(Json(st.store.rename_file(&p.user_id, &id, &name).await?))
}

async fn delete_file(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let rec = st.store.get_file(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("File not found"))?;
    st.store.delete_file(&p.user_id, &rec.id).await?;
    let _ = tokio::fs::remove_file(st.config.files_dir.join(&rec.path)).await;
    Ok(Json(json!({"message": "File deleted successfully"})))
}

async fn delete_all(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let files = st.store.list_files(&p.user_id).await?;
    for f in &files {
        st.store.delete_file(&p.user_id, &f.id).await?;
        let _ = tokio::fs::remove_file(st.config.files_dir.join(&f.path)).await;
    }
    Ok(Json(json!({"message": "All files deleted successfully", "deleted": files.len()})))
}

/// The caller's files with these ids (any foreign or unknown id: 404, nothing is done).
async fn owned_files(st: &AppState, user_id: &str, ids: &[String]) -> ApiResult<Vec<FileRecord>> {
    if ids.is_empty() {
        return Err(ApiError::unprocessable("no file ids given"));
    }
    let mut out = vec![];
    for id in ids {
        out.push(st.store.get_file(user_id, id).await?.ok_or_else(|| ApiError::not_found(format!("File {id} not found")))?);
    }
    Ok(out)
}

/// `POST /api/v2/files/batch/` (body: ids): the files as `<timestamp>_langflow_files.zip`.
async fn download_batch(State(st): State<AppState>, p: Principal, crate::extract::ApiJson(ids): crate::extract::ApiJson<Vec<String>>) -> ApiResult<Response> {
    let files = owned_files(&st, &p.user_id, &ids).await?;
    let mut entries = vec![];
    for f in &files {
        let bytes = tokio::fs::read(st.config.files_dir.join(&f.path)).await.map_err(|_| ApiError::not_found(format!("File content of {} not found", f.id)))?;
        entries.push((f.name.clone(), bytes));
    }
    let zip = crate::ziputil::write_files(&entries)?;
    let mut resp = zip.into_response();
    let name = format!("{}_langflow_files.zip", chrono::Utc::now().format("%Y%m%d_%H%M%S"));
    attachment_headers(&mut resp, &name, "application/zip");
    Ok(resp)
}

/// `DELETE /api/v2/files/batch/` (body: ids).
async fn delete_batch(State(st): State<AppState>, p: Principal, crate::extract::ApiJson(ids): crate::extract::ApiJson<Vec<String>>) -> ApiResult<Json<Value>> {
    let files = owned_files(&st, &p.user_id, &ids).await?;
    for f in &files {
        st.store.delete_file(&p.user_id, &f.id).await?;
        let _ = tokio::fs::remove_file(st.config.files_dir.join(&f.path)).await;
    }
    Ok(Json(json!({"message": format!("{} files deleted successfully", files.len())})))
}

// ---- profile pictures (bundled, original artwork) ------------------------------------------------

/// `(folder, file, background, foreground glyph)` of the bundled avatars.
const AVATARS: &[(&str, &str, &str, &str)] = &[
    ("People", "People-01.svg", "#F97316", "circle"),
    ("People", "People-02.svg", "#0EA5E9", "square"),
    ("People", "People-03.svg", "#22C55E", "triangle"),
    ("People", "People-04.svg", "#A855F7", "diamond"),
    ("Space", "Space-01.svg", "#1E293B", "planet"),
    ("Space", "Space-02.svg", "#312E81", "star"),
    ("Space", "Space-03.svg", "#0F172A", "moon"),
];

fn avatar_svg(bg: &str, glyph: &str) -> String {
    let shape = match glyph {
        "circle" => r##"<circle cx="32" cy="26" r="11" fill="#fff"/><path d="M12 56c2-11 10-17 20-17s18 6 20 17z" fill="#fff"/>"##,
        "square" => r##"<rect x="21" y="15" width="22" height="22" rx="6" fill="#fff"/><path d="M12 56c2-11 10-17 20-17s18 6 20 17z" fill="#fff"/>"##,
        "triangle" => r##"<path d="M32 12l12 22H20z" fill="#fff"/><path d="M12 56c2-11 10-17 20-17s18 6 20 17z" fill="#fff"/>"##,
        "diamond" => r##"<path d="M32 12l11 13-11 13-11-13z" fill="#fff"/><path d="M12 56c2-11 10-17 20-17s18 6 20 17z" fill="#fff"/>"##,
        "planet" => r##"<circle cx="32" cy="32" r="12" fill="#FBBF24"/><ellipse cx="32" cy="32" rx="22" ry="6" fill="none" stroke="#fff" stroke-width="3"/>"##,
        "star" => r##"<path d="M32 12l5 13h14l-11 8 4 14-12-8-12 8 4-14-11-8h14z" fill="#FDE68A"/>"##,
        _ => r##"<path d="M40 14a18 18 0 1 0 10 30 15 15 0 0 1-10-30z" fill="#E2E8F0"/>"##,
    };
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><rect width="64" height="64" rx="32" fill="{bg}"/>{shape}</svg>"#)
}

async fn list_profile_pictures() -> Json<Value> {
    Json(json!({"files": AVATARS.iter().map(|(d, f, _, _)| format!("{d}/{f}")).collect::<Vec<_>>()}))
}

async fn profile_picture(Path((folder, file)): Path<(String, String)>) -> ApiResult<Response> {
    let (_, _, bg, glyph) = AVATARS.iter().find(|(d, f, _, _)| *d == folder && *f == file).ok_or_else(|| ApiError::not_found("Profile picture not found"))?;
    let mut resp = avatar_svg(bg, glyph).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/svg+xml"));
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
    Ok(resp)
}

// ---- v1 per-flow files ---------------------------------------------------------------------------

async fn flow_dir(st: &AppState, p: &Principal, flow_id: &str) -> ApiResult<PathBuf> {
    let id = uuid::Uuid::parse_str(flow_id).map_err(|_| ApiError::unprocessable("flow_id must be a UUID"))?.to_string();
    if st.store.get_flow(&p.user_id, &id).await?.is_none() {
        return Err(ApiError::not_found("Flow not found"));
    }
    Ok(st.config.files_dir.join(id))
}

async fn upload_flow_file(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>, mp: Multipart) -> ApiResult<(StatusCode, Json<Value>)> {
    let dir = flow_dir(&st, &p, &flow_id).await?;
    let (name, bytes) = read_file_part(mp).await?;
    tokio::fs::create_dir_all(&dir).await.map_err(|e| ApiError::internal(format!("cannot create the files directory: {e}")))?;
    tokio::fs::write(dir.join(&name), &bytes).await.map_err(|e| ApiError::internal(format!("cannot store the file: {e}")))?;
    let id = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
    Ok((StatusCode::CREATED, Json(json!({"flowId": id, "file_path": format!("{id}/{name}")}))))
}

async fn list_flow_files(State(st): State<AppState>, p: Principal, Path(flow_id): Path<String>) -> ApiResult<Json<Value>> {
    let dir = flow_dir(&st, &p, &flow_id).await?;
    let mut names = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            if e.file_type().await.map(|t| t.is_file()).unwrap_or(false) {
                if let Some(n) = e.file_name().to_str() {
                    names.push(n.to_owned());
                }
            }
        }
    }
    names.sort();
    Ok(Json(json!({"files": names})))
}

async fn flow_file_path(st: &AppState, p: &Principal, flow_id: &str, file_name: &str) -> ApiResult<(PathBuf, String)> {
    let dir = flow_dir(st, p, flow_id).await?;
    let name = sanitize_name(file_name).filter(|n| n == file_name).ok_or_else(|| ApiError::unprocessable("invalid file name"))?;
    Ok((dir.join(&name), name))
}

async fn download_flow_file(State(st): State<AppState>, p: Principal, Path((flow_id, file_name)): Path<(String, String)>) -> ApiResult<Response> {
    let (path, name) = flow_file_path(&st, &p, &flow_id, &file_name).await?;
    let bytes = tokio::fs::read(&path).await.map_err(|_| ApiError::not_found("File not found"))?;
    let mut resp = bytes.into_response();
    attachment_headers(&mut resp, &name, "application/octet-stream");
    Ok(resp)
}

async fn image_flow_file(State(st): State<AppState>, p: Principal, Path((flow_id, file_name)): Path<(String, String)>) -> ApiResult<Response> {
    let (path, name) = flow_file_path(&st, &p, &flow_id, &file_name).await?;
    let bytes = tokio::fs::read(&path).await.map_err(|_| ApiError::not_found("File not found"))?;
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let ct = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return Err(ApiError::unprocessable("not an image file")),
    };
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    resp.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(resp)
}

async fn delete_flow_file(State(st): State<AppState>, p: Principal, Path((flow_id, file_name)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let (path, _) = flow_file_path(&st, &p, &flow_id, &file_name).await?;
    tokio::fs::remove_file(&path).await.map_err(|_| ApiError::not_found("File not found"))?;
    Ok(Json(json!({"message": format!("File {file_name} deleted successfully")})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_reduced_to_a_safe_basename() {
        assert_eq!(sanitize_name("a.txt").as_deref(), Some("a.txt"));
        assert_eq!(sanitize_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(sanitize_name("C:\\x\\y.csv").as_deref(), Some("y.csv"));
        for bad in ["", "..", ".", "dir/", "a\0b"] {
            assert!(sanitize_name(bad).is_none(), "{bad:?}");
        }
        assert_eq!(numbered("a.txt", 2), "a (2).txt");
        assert_eq!(numbered("noext", 1), "noext (1)");
        assert_eq!(numbered(".hidden", 1), ".hidden (1)");
    }
}
