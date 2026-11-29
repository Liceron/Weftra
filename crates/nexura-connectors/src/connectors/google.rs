//! Google Drive v3 and Sheets v4 connectors (OAuth access token or refreshable auth record).
//! Docs: <https://developers.google.com/drive/api/reference/rest/v3>,
//! <https://developers.google.com/sheets/api/reference/rest/v4/spreadsheets.values>.

use async_trait::async_trait;
use base64::Engine;
use nexura_core::http::Method;
use serde_json::{json, Value};

use crate::connector::{Call, Connector, OpDef};
use crate::connector::EffectClass;
use crate::error::{ConnectorError, Result};
use crate::http::{quote_segment, result_data, safe_id, RateProfile};
use crate::pagination::{page_items, partial, pick_cursor, resume};
use crate::params::{Field, Item, ParamSpec, Params};
use crate::rest::{api, ApiReq, RefreshSpec, RestSpec};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Fixed multipart boundary; content or metadata containing it is refused.
pub const BOUNDARY: &str = "nexura-connector-boundary-7c1e";

fn google_rest(base: Option<&str>) -> RestSpec {
    RestSpec::bearer(base).refreshing(RefreshSpec { family: "google", token_url: TOKEN_URL, github_app: false, app_jwt_provider: None })
}

/// Google Drive connector.
pub struct GoogleDriveConnector {
    ops: Vec<OpDef>,
}

impl Default for GoogleDriveConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn file_id() -> ParamSpec {
    ParamSpec::new(vec![Field::string("file_id").range(1, 128).required()])
}

impl GoogleDriveConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![
                OpDef::read(
                    "list_files",
                    "List files with page-token pagination",
                    ParamSpec::new(vec![
                        Field::string("query").max(1000),
                        Field::integer("page_size").range(1, 100).default(json!(50)),
                        Field::string("page_token"),
                        Field::string("cursor"),
                        Field::integer("max_items").range(1, 10000),
                    ]),
                ),
                OpDef::read("get_file", "Fetch file metadata", file_id()),
                OpDef::read("download_file", "Download file bytes (base64, capped by max_response_bytes)", file_id()),
                OpDef::write(
                    "upload_text",
                    "Upload a small text file (multipart/related)",
                    ParamSpec::new(vec![
                        Field::string("name").range(1, 255).required(),
                        Field::string("content").max(1_000_000).required(),
                        Field::string("mime_type").pattern(r"^[a-z]+/[a-z0-9.+-]+$").default(json!("text/plain")),
                        Field::string("parent_id").max(128),
                        Field::string("file_id").range(1, 128),
                    ]),
                )
                .effect(EffectClass::NonIdempotent),
            ],
        }
    }
}

#[async_trait]
impl Connector for GoogleDriveConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.gdrive"
    }
    fn title(&self) -> &str {
        "Google Drive"
    }
    fn description(&self) -> &str {
        "Google Drive v3 with an OAuth access token."
    }
    fn credential_type(&self) -> &str {
        "google_oauth_token"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn default_base_url(&self) -> Option<&str> {
        Some("https://www.googleapis.com")
    }
    fn rate_profile(&self) -> Option<RateProfile> {
        Some(RateProfile::Google)
    }
    fn indeterminate_status(&self) -> bool {
        true
    }
    fn rest(&self) -> RestSpec {
        google_rest(self.default_base_url())
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let spec = self.rest();
        match op.name {
            "list_files" => {
                let max_items = p.int("max_items").map(|m| m as usize);
                let native = pick_cursor(p.str("cursor"), p.str("page_token"), "page_token")?;
                let (mut token, mut offset, size) = resume(native.as_deref(), p.int_or("page_size", 50), 100, None)?;
                let mut files: Vec<Value> = Vec::new();
                let mut seen: Vec<Option<String>> = Vec::new();
                for _ in 0..call.max_pages() {
                    let current = token.clone();
                    seen.push(current.clone());
                    let mut q = vec![
                        ("pageSize".to_string(), size.to_string()),
                        ("fields".into(), "nextPageToken,incompleteSearch,files(id,name,mimeType,size,modifiedTime)".into()),
                    ];
                    if let Some(s) = p.str("query").filter(|s| !s.is_empty()) {
                        q.push(("q".into(), s.into()));
                    }
                    if let Some(t) = &token {
                        q.push(("pageToken".into(), t.clone()));
                    }
                    let data = api(call, &spec, ApiReq::get("/drive/v3/files").query(q)).await?.json()?;
                    let page = page_items(&data, Some("files"), offset)?;
                    let remaining = match max_items {
                        None => page.len(),
                        Some(m) => m.saturating_sub(files.len()),
                    };
                    let end = (offset + remaining).min(page.len());
                    files.extend(page[offset..end].iter().cloned());
                    if offset + remaining < page.len() {
                        return Ok(result_data(json!(files), Some(partial(current.as_deref(), offset + remaining, size, None)), true));
                    }
                    offset = 0;
                    token = match data.get("nextPageToken") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                        Some(Value::String(_)) => None,
                        Some(_) => return Err(ConnectorError::upstream("Drive nextPageToken must be a string")),
                    };
                    if let Some(t) = &token {
                        if seen.contains(&Some(t.clone())) {
                            let mut out = result_data(json!(files), None, true);
                            out["pagination_loop"] = json!(true);
                            return Ok(out);
                        }
                    }
                    if data.get("incompleteSearch") == Some(&json!(true)) {
                        let mut out = result_data(json!(files), token.clone(), true);
                        out["incomplete_search"] = json!(true);
                        return Ok(out);
                    }
                    if token.is_none() || max_items.is_some_and(|m| files.len() >= m) {
                        break;
                    }
                }
                let truncated = token.is_some();
                Ok(result_data(json!(files), token, truncated))
            }
            "get_file" => {
                let path = format!("/drive/v3/files/{}", safe_id(p.req_str("file_id")?, "identifier")?);
                let r = api(call, &spec, ApiReq::get(path).query([("fields", "id,name,mimeType,size,modifiedTime")])).await?;
                Ok(result_data(r.json()?, None, false))
            }
            "download_file" => {
                let path = format!("/drive/v3/files/{}", safe_id(p.req_str("file_id")?, "identifier")?);
                let r = api(call, &spec, ApiReq::get(path).query([("alt", "media")])).await?;
                Ok(result_data(json!({"size_bytes": r.body.len(), "content_base64": base64::engine::general_purpose::STANDARD.encode(&r.body)}), None, false))
            }
            _ => {
                let mime = p.str("mime_type").unwrap_or("text/plain");
                let content = p.req_str("content")?;
                let mut meta = json!({"name": p.req_str("name")?, "mimeType": mime});
                if let Some(id) = p.str("file_id") {
                    meta["id"] = json!(safe_id(id, "pre-generated Drive file id")?);
                }
                if let Some(parent) = p.str("parent_id") {
                    meta["parents"] = json!([safe_id(parent, "parent id")?]);
                }
                let meta_s = meta.to_string();
                if content.contains(BOUNDARY) || meta_s.contains(BOUNDARY) {
                    return Err(ConnectorError::invalid_params("multipart boundary occurs in file content or metadata"));
                }
                let body = format!(
                    "--{BOUNDARY}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta_s}\r\n--{BOUNDARY}\r\nContent-Type: {mime}\r\n\r\n{content}\r\n--{BOUNDARY}--"
                );
                let req = ApiReq::new(Method::Post, "/upload/drive/v3/files")
                    .write()
                    .query([("uploadType", "multipart"), ("fields", "id,name")])
                    .content(body.into_bytes())
                    .header("Content-Type", &format!("multipart/related; boundary={BOUNDARY}"));
                let r = api(call, &spec, req).await?.json()?;
                Ok(result_data(json!({"id": r.get("id"), "name": r.get("name")}), None, false))
            }
        }
    }
}

/// Google Sheets connector.
pub struct GoogleSheetsConnector {
    ops: Vec<OpDef>,
}

impl Default for GoogleSheetsConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn sheet_fields() -> Vec<Field> {
    vec![Field::string("spreadsheet_id").range(1, 128).required(), Field::string("range").range(1, 200).required()]
}

fn sheet_spec(mut extra: Vec<Field>) -> ParamSpec {
    let mut f = sheet_fields();
    f.append(&mut extra);
    ParamSpec::new(f)
}

impl GoogleSheetsConnector {
    /// Build the connector.
    pub fn new() -> Self {
        let write = || sheet_spec(vec![Field::array("values", Item::Row).range(1, 1000).required()]);
        Self {
            ops: vec![
                OpDef::read("read_range", "Read an A1 range", sheet_spec(vec![Field::integer("max_items").range(1, 10000)])),
                OpDef::write("append_rows", "Append rows after the table in the range", write()),
                OpDef::write("update_range", "Overwrite a range", write()),
            ],
        }
    }

    fn values_path(p: &Params) -> Result<String> {
        Ok(format!("/v4/spreadsheets/{}/values/{}", safe_id(p.req_str("spreadsheet_id")?, "identifier")?, quote_segment(p.req_str("range")?)))
    }
}

#[async_trait]
impl Connector for GoogleSheetsConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.gsheets"
    }
    fn title(&self) -> &str {
        "Google Sheets"
    }
    fn description(&self) -> &str {
        "Google Sheets v4 values API with an OAuth access token."
    }
    fn credential_type(&self) -> &str {
        "google_oauth_token"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn default_base_url(&self) -> Option<&str> {
        Some("https://sheets.googleapis.com")
    }
    fn rate_profile(&self) -> Option<RateProfile> {
        Some(RateProfile::Google)
    }
    fn indeterminate_status(&self) -> bool {
        true
    }
    fn rest(&self) -> RestSpec {
        google_rest(self.default_base_url())
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let spec = self.rest();
        match op.name {
            "read_range" => {
                let data = api(call, &spec, ApiReq::get(Self::values_path(&p)?)).await?.json()?;
                let rows = page_items(&data, Some("values"), 0)?;
                let max = p.int("max_items").map(|m| m as usize);
                let truncated = max.is_some_and(|m| rows.len() > m);
                let rows: Vec<Value> = rows.into_iter().take(max.unwrap_or(usize::MAX)).collect();
                Ok(result_data(json!(rows), None, truncated))
            }
            "append_rows" => {
                let req = ApiReq::post_write(format!("{}:append", Self::values_path(&p)?))
                    .query([("valueInputOption", "USER_ENTERED"), ("insertDataOption", "INSERT_ROWS")])
                    .json(json!({"values": p.get("values")}));
                let r = api(call, &spec, req).await?.json()?;
                let u = r.get("updates").cloned().unwrap_or_else(|| json!({}));
                Ok(result_data(json!({"updated_range": u.get("updatedRange"), "updated_rows": u.get("updatedRows")}), None, false))
            }
            _ => {
                let req = ApiReq::new(Method::Put, Self::values_path(&p)?)
                    .write()
                    .query([("valueInputOption", "USER_ENTERED")])
                    .json(json!({"range": p.req_str("range")?, "values": p.get("values")}));
                let r = api(call, &spec, req).await?.json()?;
                Ok(result_data(json!({"updated_range": r.get("updatedRange"), "updated_cells": r.get("updatedCells")}), None, false))
            }
        }
    }
}
