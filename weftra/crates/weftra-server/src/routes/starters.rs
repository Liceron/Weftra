//! Starter projects: `GET /api/v1/starter-projects/` (the raw flow documents) and
//! `GET /api/v1/flows/basic_examples/` (the same flows as read-only `FlowRead` rows of the
//! "Starter Projects" folder). Loaded once at startup from `ServerConfig::starters_dir`.

use std::path::Path;

use axum::extract::State;
use axum::routing::get;
use axum::Json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::routes::both;
use crate::state::AppState;

/// Folder name Langflow shows the starters under.
pub const STARTER_FOLDER: &str = "Starter Projects";

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/starter-projects", get(starter_projects));
    both(r, "/api/v1/flows/basic_examples", get(basic_examples))
}

/// Every `*.json` file of `dir` that parses as a flow document with a graph, ordered by file name.
/// Unreadable files are skipped with a warning.
pub fn load_starters(dir: &Path) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        tracing::warn!("starters directory {} is not readable", dir.display());
        return vec![];
    };
    let mut paths: Vec<_> = rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    paths.sort();
    let mut out = vec![];
    for p in paths {
        let parsed = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        match parsed {
            Some(mut v) if v.get("data").is_some_and(Value::is_object) => {
                if v.get("name").and_then(Value::as_str).is_none() {
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("Starter").to_owned();
                    v["name"] = Value::String(stem);
                }
                out.push(v);
            }
            _ => tracing::warn!("skipping starter {}: not a flow document", p.display()),
        }
    }
    out
}

/// Stable id of a starter (derived from its name, so links survive restarts).
fn starter_id(name: &str) -> String {
    let d = Sha256::digest(format!("weftra/starter/{name}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x50; // version nibble 5 (name-based)
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    uuid::Uuid::from_bytes(b).to_string()
}

async fn starter_projects(State(st): State<AppState>) -> Json<Value> {
    Json(Value::Array(st.starters.to_vec()))
}

async fn basic_examples(State(st): State<AppState>) -> Json<Value> {
    let rows: Vec<Value> = st
        .starters
        .iter()
        .map(|s| {
            let name = s["name"].as_str().unwrap_or("Starter");
            json!({
                "id": starter_id(name), "name": name, "description": s.get("description").cloned().unwrap_or(Value::Null),
                "data": s["data"], "is_component": false, "updated_at": s.get("updated_at").cloned().unwrap_or(Value::Null),
                "webhook": false, "endpoint_name": null, "tags": s.get("tags").cloned().unwrap_or_else(|| json!([])), "locked": true,
                "mcp_enabled": false, "access_type": "PRIVATE", "flow_type": "workflow", "user_id": null, "folder_id": null,
                "folder_name": STARTER_FOLDER, "icon": s.get("icon").cloned().unwrap_or(Value::Null),
                "icon_bg_color": s.get("icon_bg_color").cloned().unwrap_or(Value::Null), "gradient": s.get("gradient").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Json(Value::Array(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_ids_are_stable_uuids() {
        let a = starter_id("Basic Prompting");
        assert_eq!(a, starter_id("Basic Prompting"));
        assert_ne!(a, starter_id("Memory Chatbot"));
        assert!(uuid::Uuid::parse_str(&a).is_ok());
    }
}
