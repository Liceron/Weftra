//! `/api/v2/mcp/servers`: the caller's MCP server configurations (Langflow `v2/mcp.py`).
//!
//! Configs (`{command, args, env, url, headers, type}`) are stored encrypted in `mcp_server`, one row per
//! `(user, name)`. Reads are redacted: every non-empty `env` / `headers` value and the value of each
//! `--headers NAME VALUE` argument triple become `********`; a PATCH or POST that sends the mask back keeps
//! the stored secret. stdio servers (`command`) need `--allow-mcp-stdio` and a superuser.
//! `?action_count=true` contacts each HTTP server (5 s, destination policy applied) for its mode and
//! tool count.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::model::McpServerRow;
use crate::routes::both;
use crate::state::AppState;

/// Mask shown instead of stored credentials (Langflow's `MCP_CONFIG_VALUE_MASK`).
pub(crate) const MASK: &str = "********";
const SECRET_MAPS: &[&str] = &["env", "headers"];

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v2/mcp/servers", get(list_servers));
    both(r, "/api/v2/mcp/servers/{name}", get(get_server).post(add_server).patch(patch_server).delete(delete_server))
}

/// Positions of the values of repeated `--headers NAME VALUE` options, keyed by lowercased name.
fn header_arg_positions(args: &[Value]) -> Vec<(String, usize)> {
    let mut out = vec![];
    let mut i = 0;
    while i + 2 < args.len() {
        if args[i].as_str() == Some("--headers") {
            out.push((args[i + 1].as_str().unwrap_or_default().to_lowercase(), i + 2));
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

/// A copy of `config` without credential values.
pub(crate) fn redact(config: &Value) -> Value {
    let mut c = config.clone();
    for map in SECRET_MAPS {
        if let Some(Value::Object(m)) = c.get_mut(*map) {
            for v in m.values_mut() {
                if v.as_str().is_some_and(|s| !s.is_empty()) || !(v.is_null() || v.is_string()) {
                    *v = json!(MASK);
                }
            }
        }
    }
    if let Some(Value::Array(args)) = c.get_mut("args") {
        for (_, i) in header_arg_positions(&args.clone()) {
            if args[i].as_str().is_some_and(|s| !s.is_empty()) {
                args[i] = json!(MASK);
            }
        }
    }
    c
}

/// Replace masks in `config` by the stored values of `existing` (a mask may only keep an existing key).
pub(crate) fn restore_secrets(config: &mut Value, existing: Option<&Value>) -> Result<(), String> {
    for map in SECRET_MAPS {
        let prev = existing.and_then(|e| e.get(*map)).and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(Value::Object(m)) = config.get_mut(*map) {
            for (k, v) in m.iter_mut() {
                if v.as_str() == Some(MASK) {
                    *v = prev.get(k).cloned().ok_or_else(|| "A redacted MCP credential can only preserve an existing value.".to_owned())?;
                }
            }
        }
    }
    if let Some(Value::Array(args)) = config.get_mut("args") {
        if args.iter().any(|a| a.as_str() == Some(MASK)) {
            let prev_args: Vec<Value> = existing.and_then(|e| e.get("args")).and_then(Value::as_array).cloned().unwrap_or_default();
            let prev = header_arg_positions(&prev_args);
            let cur = header_arg_positions(args);
            for (name, i) in &cur {
                if args[*i].as_str() != Some(MASK) {
                    continue;
                }
                let occurrence = cur.iter().take_while(|(_, j)| j != i).filter(|(n, _)| n == name).count();
                let olds: Vec<usize> = prev.iter().filter(|(n, _)| n == name).map(|(_, j)| *j).collect();
                if olds.len() != cur.iter().filter(|(n, _)| n == name).count() {
                    return Err("Redacted MCP header arguments require unchanged header names and duplicate counts.".into());
                }
                args[*i] = prev_args[olds[occurrence]].clone();
            }
            if args.iter().any(|a| a.as_str() == Some(MASK)) {
                return Err("A redacted MCP argument can only preserve an existing header value.".into());
            }
        }
    }
    Ok(())
}

fn is_stdio(config: &Value) -> bool {
    config.get("command").and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty()) || config.get("mode").and_then(Value::as_str).is_some_and(|m| m.eq_ignore_ascii_case("stdio"))
}

/// `stdio`, `sse` or `streamable_http` (Langflow's `_derive_transport`).
pub(crate) fn transport_of(config: &Value) -> Option<&'static str> {
    if is_stdio(config) {
        return Some("stdio");
    }
    match config.get("type").or_else(|| config.get("mode")).and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
        Some("sse") => Some("sse"),
        Some(_) => Some("streamable_http"),
        None if config.get("url").and_then(Value::as_str).is_some() => Some("streamable_http"),
        None => None,
    }
}

fn check_config(st: &AppState, p: &Principal, config: &Value) -> ApiResult<()> {
    if !config.is_object() {
        return Err(ApiError::unprocessable("the server configuration must be an object"));
    }
    if is_stdio(config) && !(st.config.allow_mcp_stdio && p.is_superuser) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "stdio MCP servers can only be added by a superuser when the server runs with --allow-mcp-stdio"));
    }
    if transport_of(config).is_none() {
        return Err(ApiError::unprocessable("the server configuration needs a command (stdio) or a url"));
    }
    Ok(())
}

/// The body without `name`; a `name` different from the path is refused (names are immutable).
fn without_name(name: &str, mut body: Value) -> ApiResult<Value> {
    if let Value::Object(m) = &mut body {
        if let Some(n) = m.remove("name") {
            if n.as_str() != Some(name) {
                return Err(ApiError::unprocessable("The server name in the body must match the path; server names cannot be changed."));
            }
        }
    }
    Ok(body)
}

pub(crate) fn decrypt_row(st: &AppState, row: &McpServerRow) -> ApiResult<Value> {
    let plain = st.crypto.decrypt(&row.config).map_err(|_| ApiError::internal("the stored MCP server configuration could not be decrypted"))?;
    serde_json::from_str(&plain).map_err(|_| ApiError::internal("the stored MCP server configuration is invalid"))
}

fn encrypt(st: &AppState, config: &Value) -> ApiResult<String> {
    st.crypto.encrypt(&config.to_string()).map_err(|_| ApiError::internal("could not encrypt the configuration"))
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    action_count: bool,
}

async fn list_servers(State(st): State<AppState>, p: Principal, Query(q): Query<ListQuery>) -> ApiResult<Json<Vec<Value>>> {
    let rows = st.store.list_mcp_servers(&p.user_id).await?;
    if !q.action_count {
        return Ok(Json(rows.iter().map(|r| json!({"name": r.name, "mode": null, "toolsCount": null})).collect()));
    }
    let mut checks = vec![];
    for r in &rows {
        let cfg = decrypt_row(&st, r)?;
        let st = st.clone();
        let name = r.name.clone();
        checks.push(async move { probe(&st, &name, &cfg).await });
    }
    Ok(Json(futures::future::join_all(checks).await))
}

/// `{name, mode, toolsCount, error?}` of one server (5 s budget).
async fn probe(st: &AppState, name: &str, cfg: &Value) -> Value {
    let mut info = json!({"name": name, "mode": null, "toolsCount": null});
    match transport_of(cfg) {
        Some("stdio") => {
            info["mode"] = json!("Stdio");
            info["error"] = json!("stdio servers are not started for a status check");
        }
        Some("sse") => {
            info["mode"] = json!("SSE");
            info["error"] = json!("status checks of legacy SSE servers are not supported");
        }
        Some(_) => {
            info["mode"] = json!("Streamable_HTTP");
            match tokio::time::timeout(Duration::from_secs(5), count_tools(st, cfg)).await {
                Ok(Ok(n)) => info["toolsCount"] = json!(n),
                Ok(Err(e)) => info["error"] = json!(e),
                Err(_) => info["error"] = json!("timed out after 5 seconds"),
            }
        }
        None => info["error"] = json!("the configuration has no command or url"),
    }
    info
}

async fn count_tools(st: &AppState, cfg: &Value) -> Result<usize, String> {
    let url = cfg.get("url").and_then(Value::as_str).ok_or_else(|| "the configuration has no url".to_owned())?;
    crate::outbound::check_url(url, st.config.allow_private_destinations)?;
    let mut hc = nexura_mcp::HttpClientConfig::new(url);
    hc.request_timeout = Duration::from_secs(5);
    let mut secrets: Vec<String> = vec![];
    if let Some(Value::Object(h)) = cfg.get("headers") {
        for (k, v) in h {
            if let Some(v) = v.as_str() {
                hc = hc.header(k, v);
                secrets.push(v.to_owned());
            }
        }
    }
    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let transport = std::sync::Arc::new(nexura_mcp::StreamableHttpTransport::new(st.http(), hc));
    let cc = nexura_mcp::ClientConfig { request_timeout: Duration::from_secs(5), ..nexura_mcp::ClientConfig::default() };
    // errors are summarised without echoing header values
    let client = nexura_mcp::McpClient::connect(transport, cc).await.map_err(|e| format!("could not connect: {}", nexura_core::http::safe_error_snippet(&e.to_string(), &secrets)))?;
    let tools = client.list_tools().await.map_err(|e| format!("tools/list failed: {}", nexura_core::http::safe_error_snippet(&e.to_string(), &secrets)));
    let _ = client.close().await;
    Ok(tools?.len())
}

async fn get_server(State(st): State<AppState>, p: Principal, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let row = st.store.get_mcp_server(&p.user_id, &name).await?.ok_or_else(|| ApiError::not_found("Server not found."))?;
    Ok(Json(redact(&decrypt_row(&st, &row)?)))
}

async fn add_server(State(st): State<AppState>, p: Principal, Path(name): Path<String>, ApiJson(body): ApiJson<Value>) -> ApiResult<Json<Value>> {
    if name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err(ApiError::unprocessable("invalid server name"));
    }
    let mut config = without_name(&name, body)?;
    if config.to_string().contains(MASK) {
        restore_secrets(&mut config, None).map_err(ApiError::unprocessable)?;
    }
    check_config(&st, &p, &config)?;
    if st.store.get_mcp_server(&p.user_id, &name).await?.is_some() {
        return Err(ApiError::conflict("Server already exists."));
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let row = McpServerRow { id: uuid::Uuid::new_v4().to_string(), user_id: p.user_id.clone(), name: name.clone(), config: encrypt(&st, &config)?, created_at: now.clone(), updated_at: now };
    st.store.create_mcp_server(&row).await?;
    Ok(Json(redact(&config)))
}

async fn patch_server(State(st): State<AppState>, p: Principal, Path(name): Path<String>, ApiJson(body): ApiJson<Value>) -> ApiResult<Json<Value>> {
    let row = st.store.get_mcp_server(&p.user_id, &name).await?.ok_or_else(|| ApiError::not_found("Server not found."))?;
    let existing = decrypt_row(&st, &row)?;
    let patch = without_name(&name, body)?;
    let Value::Object(patch) = patch else { return Err(ApiError::unprocessable("the server configuration must be an object")) };
    let mut merged: Map<String, Value> = existing.as_object().cloned().unwrap_or_default();
    for (k, v) in patch {
        if v.is_null() {
            merged.remove(&k);
        } else {
            merged.insert(k, v);
        }
    }
    let mut config = Value::Object(merged);
    restore_secrets(&mut config, Some(&existing)).map_err(ApiError::unprocessable)?;
    check_config(&st, &p, &config)?;
    if !st.store.update_mcp_server(&p.user_id, &name, &encrypt(&st, &config)?).await? {
        return Err(ApiError::not_found("Server not found."));
    }
    Ok(Json(redact(&config)))
}

async fn delete_server(State(st): State<AppState>, p: Principal, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    if !st.store.delete_mcp_server(&p.user_id, &name).await? {
        return Err(ApiError::not_found("Server not found."));
    }
    Ok(Json(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_and_restoration_round_trip() {
        let stored = json!({"command": "uvx", "args": ["mcp-proxy", "--headers", "Authorization", "Bearer s3cr3t", "http://x"], "env": {"TOKEN": "t0k", "EMPTY": ""}});
        let shown = redact(&stored);
        assert_eq!(shown["env"]["TOKEN"], MASK);
        assert_eq!(shown["env"]["EMPTY"], "");
        assert_eq!(shown["args"][3], MASK);
        assert!(!shown.to_string().contains("s3cr3t") && !shown.to_string().contains("t0k"));
        let mut back = shown.clone();
        restore_secrets(&mut back, Some(&stored)).unwrap();
        assert_eq!(back, stored);
        // a mask for a key that never existed is refused
        let mut bad = json!({"env": {"NEW": MASK}});
        assert!(restore_secrets(&mut bad, Some(&stored)).is_err());
        assert_eq!(transport_of(&json!({"url": "http://h/mcp"})), Some("streamable_http"));
        assert_eq!(transport_of(&json!({"url": "http://h/sse", "type": "sse"})), Some("sse"));
        assert_eq!(transport_of(&stored), Some("stdio"));
    }
}
