//! `/api/v1/custom_component*` and `/api/v1/validate/*` with Rust semantics (spec 10, 2.8).
//!
//! A "custom component" is first a compiled (or worker-provided) component in the registry: these routes
//! resolve it by type and serve its template, and `/custom_component/update` runs the component's
//! build-config refresh (`ComponentRegistry::refresh_node_for`, with the caller's user and flow, so
//! host-service dropdowns list that user's entries).
//!
//! By default `code` is never parsed or executed and unknown types answer 400. With Python custom
//! components enabled (`WEFTRA_PYTHON_COMPONENTS`, opt-in) a request whose type is not registered and
//! that carries Python `code` goes to the Python worker (`describe`, `update`, `validate`), always for an
//! authenticated caller (these routes require a principal).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::Json;
use weftra_core::component::RefreshContext;
use weftra_core::wire::FrontendNode;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::routes::both;
use crate::state::AppState;
use crate::workers::{WorkerError, EDIT_TIMEOUT};

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/custom_component", post(custom_component));
    let r = both(r, "/api/v1/custom_component/update", post(update_component));
    let r = both(r, "/api/v1/validate/code", post(validate_code));
    both(r, "/api/v1/validate/prompt", post(validate_prompt))
}

const UNSUPPORTED: &str = "Custom Python code is not supported by weftra";

fn unsupported() -> ApiError {
    ApiError::with_detail(StatusCode::BAD_REQUEST, json!({"error": UNSUPPORTED, "traceback": ""}))
}

/// 400 `{error, traceback}` for a failed worker call (Langflow's shape for component build errors).
fn worker_failure(e: WorkerError) -> ApiError {
    ApiError::with_detail(StatusCode::BAD_REQUEST, json!({"error": e.to_string(), "traceback": e.traceback()}))
}

/// Python source worth sending to the worker (not empty, not a compiled component's stub).
fn python_code(code: Option<&str>) -> Option<&str> {
    code.filter(|c| {
        let t = c.trim_start();
        !t.is_empty() && !t.starts_with(crate::workers::component::NATIVE_CODE_PREFIX)
    })
}

/// The class a frontend node names (`metadata.component_class_name`).
fn class_name_of(node: Option<&Value>) -> Value {
    node.and_then(|n| n.pointer("/metadata/component_class_name")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(Value::from).unwrap_or(Value::Null)
}

/// [`resolve_type`] for a request that may carry Python code: with the Python worker on, a code request
/// is not matched by display name (a custom component may share a built-in's label).
fn resolve_for_code(st: &AppState, explicit: Option<&str>, node: Option<&Value>, code: Option<&str>) -> Option<String> {
    if st.workers().python_enabled() && python_code(code).is_some() {
        resolve_type_by(st, explicit, node, false)
    } else {
        resolve_type(st, explicit, node)
    }
}

/// The registered type a request refers to: explicit `type`, `metadata.component_class_name`, the
/// node's `type` / `key`, or its display name.
fn resolve_type(st: &AppState, explicit: Option<&str>, node: Option<&Value>) -> Option<String> {
    resolve_type_by(st, explicit, node, true)
}

fn resolve_type_by(st: &AppState, explicit: Option<&str>, node: Option<&Value>, by_display_name: bool) -> Option<String> {
    let reg = &st.registry;
    let mut candidates: Vec<String> = vec![];
    if let Some(t) = explicit {
        candidates.push(t.to_owned());
    }
    if let Some(n) = node {
        for ptr in ["/metadata/component_class_name", "/type", "/key", "/name"] {
            if let Some(s) = n.pointer(ptr).and_then(Value::as_str) {
                candidates.push(s.to_owned());
            }
        }
    }
    for c in &candidates {
        if let Some(name) = reg.canonical_name(c) {
            return Some(name.to_owned());
        }
    }
    if !by_display_name {
        return None;
    }
    let display = node.and_then(|n| n.get("display_name")).and_then(Value::as_str)?;
    reg.names().into_iter().find(|n| reg.template(n).is_some_and(|t| t.display_name == display)).map(str::to_owned)
}

#[derive(Debug, Deserialize)]
struct CustomBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    frontend_node: Option<Value>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

async fn custom_component(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<CustomBody>) -> ApiResult<Json<Value>> {
    let workers = st.workers();
    let resolved = resolve_for_code(&st, b.kind.as_deref(), b.frontend_node.as_ref(), b.code.as_deref());
    let (pool, code) = match (resolved, workers.python(), python_code(b.code.as_deref())) {
        (Some(ty), _, _) => {
            let node = st.registry.frontend_node(&ty).ok_or_else(unsupported)?;
            return Ok(Json(json!({"data": node, "type": ty})));
        }
        (None, Some(pool), Some(code)) => (pool.clone(), code.to_owned()),
        _ => return Err(unsupported()),
    };
    // Python custom component (opt-in): the worker builds the template from the code
    let mut body = Map::new();
    body.insert("code".into(), Value::from(code));
    body.insert("frontend_node".into(), b.frontend_node.clone().unwrap_or(Value::Null));
    body.insert("class_name".into(), class_name_of(b.frontend_node.as_ref()));
    body.insert("user_id".into(), Value::from(p.user_id));
    let resp = pool.call("describe", body, EDIT_TIMEOUT).await.map_err(worker_failure)?;
    let node = resp.get("frontend_node").cloned().ok_or_else(|| ApiError::internal("the Python worker returned no frontend node"))?;
    let ty = resp.get("type").and_then(Value::as_str).unwrap_or("CustomComponent");
    Ok(Json(json!({"data": node, "type": ty})))
}

#[derive(Debug, Deserialize)]
struct UpdateBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    frontend_node: Option<Value>,
    #[serde(default)]
    field: Option<String>,
    #[serde(default)]
    field_value: Value,
    #[serde(default)]
    template: Option<Value>,
    #[serde(default)]
    tool_mode: Option<bool>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    flow_id: Option<String>,
}

async fn update_component(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<UpdateBody>) -> ApiResult<Json<Value>> {
    let ty = match resolve_for_code(&st, b.kind.as_deref(), b.frontend_node.as_ref(), b.code.as_deref()) {
        Some(ty) => ty,
        None => return update_python_component(&st, &p, b).await,
    };
    let mut node_json = match b.frontend_node.clone() {
        Some(v @ Value::Object(_)) => v,
        _ => serde_json::to_value(st.registry.frontend_node(&ty).ok_or_else(unsupported)?).map_err(|e| ApiError::internal(e.to_string()))?,
    };
    if let Some(t @ Value::Object(_)) = &b.template {
        node_json["template"] = t.clone();
    }
    let node: FrontendNode = serde_json::from_value(node_json).map_err(|e| ApiError::unprocessable(format!("invalid frontend node: {e}")))?;
    // the flow (when given) must be the caller's
    let flow_id = match b.flow_id.filter(|f| !f.is_empty()) {
        Some(f) => Some(st.store.get_flow(&p.user_id, &f).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?.id),
        None => None,
    };
    let rctx = RefreshContext::new(Some(p.user_id.clone()), flow_id);
    let field = b.field.unwrap_or_default();
    let refreshed = st.registry.refresh_node_for(&ty, node, &field, &b.field_value, b.tool_mode, &rctx).await.map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(serde_json::to_value(refreshed).map_err(|e| ApiError::internal(e.to_string()))?))
}

/// `/custom_component/update` for a Python custom component (opt-in): the worker rebuilds the template from
/// the code and runs the component's `update_build_config` / `update_outputs`. `load_from_db` fields are
/// resolved from the caller's variables.
async fn update_python_component(st: &AppState, p: &Principal, b: UpdateBody) -> ApiResult<Json<Value>> {
    let workers = st.workers();
    let (Some(pool), Some(code)) = (workers.python(), python_code(b.code.as_deref())) else { return Err(unsupported()) };
    if let Some(f) = b.flow_id.as_deref().filter(|f| !f.is_empty()) {
        st.store.get_flow(&p.user_id, f).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
    }
    let template = b.template.clone().or_else(|| b.frontend_node.as_ref().and_then(|n| n.get("template").cloned())).unwrap_or_else(|| json!({}));
    let resolver = crate::state::DbVariables::new(st.store.clone(), st.crypto.clone(), Some(p.user_id.clone()), st.config.env_variable_fallback);
    let mut variables = Map::new();
    for (name, f) in template.as_object().into_iter().flatten() {
        let var = f.get("value").and_then(Value::as_str).filter(|v| !v.is_empty());
        if let (Some(true), Some(var)) = (f.get("load_from_db").and_then(Value::as_bool), var) {
            if let Some(v) = resolver.lookup_value(var).await {
                variables.insert(name.clone(), Value::from(v));
            }
        }
    }
    let mut body = Map::new();
    body.insert("code".into(), Value::from(code));
    body.insert("class_name".into(), class_name_of(b.frontend_node.as_ref()));
    body.insert("template".into(), template);
    body.insert("field".into(), b.field.map(Value::from).unwrap_or(Value::Null));
    body.insert("field_value".into(), b.field_value);
    body.insert("tool_mode".into(), Value::from(b.tool_mode.unwrap_or(false)));
    body.insert("variables".into(), Value::Object(variables));
    body.insert("user_id".into(), Value::from(p.user_id.clone()));
    let resp = pool.call("update", body, EDIT_TIMEOUT).await.map_err(|e| ApiError::bad_request(e.to_string()))?;
    resp.get("frontend_node").cloned().map(Json).ok_or_else(|| ApiError::internal("the Python worker returned no frontend node"))
}

#[derive(Debug, Deserialize)]
struct CodeBody {
    code: String,
}

/// Langflow's `{imports: {errors}, function: {errors}}`. Without Python components the body is not read and
/// the answer is fixed; with them the worker checks the code (syntax and imports, nothing is run).
async fn validate_code(State(st): State<AppState>, _p: Principal, req: axum::extract::Request) -> ApiResult<Json<Value>> {
    let workers = st.workers();
    let Some(pool) = workers.python() else {
        return Ok(Json(json!({"imports": {"errors": []}, "function": {"errors": ["Python code execution is not supported"]}})));
    };
    let ApiJson(b) = <ApiJson<CodeBody> as axum::extract::FromRequest<AppState>>::from_request(req, &st).await?;
    let mut body = Map::new();
    body.insert("code".into(), Value::from(b.code));
    let resp = pool.call("validate", body, EDIT_TIMEOUT).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "imports": resp.get("imports").cloned().unwrap_or_else(|| json!({"errors": []})),
        "function": resp.get("function").cloned().unwrap_or_else(|| json!({"errors": []})),
    })))
}

/// Variables of a prompt: `{name}` (f-string; `{{` / `}}` are literal braces) or `{{name}}` (mustache),
/// in order of first appearance.
pub(crate) fn prompt_variables(template: &str, mustache: bool) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = vec![];
    let mut push = |name: &str| {
        let n = name.trim();
        if !n.is_empty() && !out.iter().any(|x| x == n) {
            out.push(n.to_owned());
        }
    };
    let valid = |n: &str| {
        let n = n.trim();
        !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || c == '_') && !n.starts_with(|c: char| c.is_ascii_digit())
    };
    if mustache {
        let mut rest = template;
        while let Some(s) = rest.find("{{") {
            let after = &rest[s + 2..];
            let Some(e) = after.find("}}") else { break };
            if valid(&after[..e]) {
                push(&after[..e]);
            }
            rest = &after[e + 2..];
        }
        return Ok(out);
    }
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '{' if chars.get(i + 1) == Some(&'{') => i += 2,
            '}' if chars.get(i + 1) == Some(&'}') => i += 2,
            '{' => {
                let end = chars[i + 1..].iter().position(|c| *c == '}').ok_or_else(|| "unmatched '{' in the template".to_owned())?;
                let name: String = chars[i + 1..i + 1 + end].iter().collect();
                if !valid(&name) {
                    return Err(format!("invalid variable name '{name}'"));
                }
                push(&name);
                i += end + 2;
            }
            '}' => return Err("single '}' encountered in the template".into()),
            _ => i += 1,
        }
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct PromptBody {
    #[serde(default)]
    name: Option<String>,
    template: String,
    #[serde(default)]
    custom_fields: Option<Map<String, Value>>,
    #[serde(default)]
    frontend_node: Option<Value>,
    #[serde(default)]
    mustache: Option<bool>,
}

async fn validate_prompt(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<PromptBody>) -> ApiResult<Json<Value>> {
    let mustache = b.mustache.unwrap_or_else(|| b.frontend_node.as_ref().and_then(|n| n.pointer("/template/use_double_brackets/value")).and_then(Value::as_bool).unwrap_or(false));
    let vars = prompt_variables(&b.template, mustache).map_err(|e| ApiError::bad_request(format!("Invalid template: {e}")))?;
    // the component's own refresh adds the variable fields (Prompt Template's update_build_config)
    let mut node = b.frontend_node.clone();
    if let Some(n) = &b.frontend_node {
        if let Some(ty) = resolve_type(&st, None, Some(n)) {
            if let Ok(fe) = serde_json::from_value::<FrontendNode>(n.clone()) {
                let field = b.name.clone().unwrap_or_else(|| "template".into());
                let rctx = RefreshContext::new(Some(p.user_id.clone()), None);
                if let Ok(r) = st.registry.refresh_node_for(&ty, fe, &field, &Value::String(b.template.clone()), None, &rctx).await {
                    node = serde_json::to_value(r).ok();
                }
            }
        }
    }
    let mut custom = b.custom_fields.unwrap_or_default();
    custom.insert(b.name.unwrap_or_else(|| "template".into()), json!(vars));
    if let Some(Value::Object(n)) = &mut node {
        n.insert("custom_fields".into(), Value::Object(custom));
    }
    Ok(Json(json!({"input_variables": vars, "frontend_node": node})))
}

#[cfg(test)]
mod tests {
    use super::prompt_variables;

    #[test]
    fn prompt_variables_follow_fstring_and_mustache_rules() {
        assert_eq!(prompt_variables("Hi {name}, {{literal}} {topic} {name}", false).unwrap(), vec!["name", "topic"]);
        assert!(prompt_variables("bad {", false).is_err());
        assert!(prompt_variables("bad }", false).is_err());
        assert!(prompt_variables("{1abc}", false).is_err());
        assert_eq!(prompt_variables("Hi {{ name }} and {{x}} {single}", true).unwrap(), vec!["name", "x"]);
    }
}
