//! `/api/v1/models/*` and `/api/v1/model_options/*` (Langflow's `models.py`, `model_options.py`).
//!
//! Providers and their credential variables follow Langflow's `MODEL_PROVIDER_METADATA`; the model lists
//! come from the bundled `nexura-catalog` (context window, tool calling, reasoning, deprecation). A
//! provider is configured when every required variable exists among the caller's global variables (or,
//! with `--env-variables`, in the process environment). Enabled/disabled models and the default models
//! are stored as the caller's variables `__enabled_models__`, `__disabled_models__`,
//! `__default_language_model__`, `__default_embedding_model__` (Langflow's names).

use std::collections::{BTreeMap, HashSet};

use axum::extract::{Query, State};
use axum::routing::get;
use axum::Json;
use nexura_catalog::{Capability, Catalog};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::model::{Variable, VariableKind};
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/models", get(list_models));
    let r = both(r, "/api/v1/models/providers", get(providers));
    let r = both(r, "/api/v1/models/provider-descriptors", get(descriptors));
    let r = both(r, "/api/v1/models/provider-variable-mapping", get(variable_mapping));
    let r = both(r, "/api/v1/models/enabled_providers", get(enabled_providers));
    let r = both(r, "/api/v1/models/enabled_models", get(get_enabled_models).post(set_enabled_models));
    let r = both(r, "/api/v1/models/default_model", get(get_default).post(set_default).delete(delete_default));
    let r = both(r, "/api/v1/model_options/language", get(language_options));
    both(r, "/api/v1/model_options/embedding", get(embedding_options))
}

struct Var {
    name: &'static str,
    key: &'static str,
    required: bool,
    secret: bool,
}

struct Provider {
    name: &'static str,
    id: &'static str,
    icon: &'static str,
    /// `litellm_provider` values of the catalog rows.
    catalog: &'static [&'static str],
    vars: &'static [Var],
    live: bool,
}

const fn v(name: &'static str, key: &'static str, required: bool, secret: bool) -> Var {
    Var { name, key, required, secret }
}

const PROVIDERS: &[Provider] = &[
    Provider { name: "OpenAI", id: "openai", icon: "OpenAI", catalog: &["openai"], vars: &[v("OpenAI API Key", "OPENAI_API_KEY", true, true), v("OpenAI Base URL", "OPENAI_BASE_URL", false, false)], live: false },
    Provider { name: "Anthropic", id: "anthropic", icon: "Anthropic", catalog: &["anthropic"], vars: &[v("Anthropic API Key", "ANTHROPIC_API_KEY", true, true)], live: false },
    Provider { name: "Google Generative AI", id: "google-generative-ai", icon: "GoogleGenerativeAI", catalog: &["gemini"], vars: &[v("Google API Key", "GOOGLE_API_KEY", true, true)], live: false },
    Provider { name: "Ollama", id: "ollama", icon: "Ollama", catalog: &["ollama"], vars: &[v("Ollama Base URL", "OLLAMA_BASE_URL", true, false)], live: true },
    Provider { name: "Groq", id: "groq", icon: "Groq", catalog: &["groq"], vars: &[v("Groq API Key", "GROQ_API_KEY", true, true)], live: false },
    Provider { name: "Azure OpenAI", id: "azure-openai", icon: "Azure", catalog: &["azure"], vars: &[v("Azure OpenAI API Key", "AZURE_OPENAI_API_KEY", true, true)], live: false },
    Provider {
        name: "Azure AI Foundry",
        id: "azure-ai-foundry",
        icon: "Azure",
        catalog: &[],
        vars: &[v("Azure AI Foundry API Key", "AZURE_AI_FOUNDRY_API_KEY", true, true), v("Azure AI Foundry Endpoint", "AZURE_AI_FOUNDRY_ENDPOINT", true, false), v("Azure AI Foundry API Version", "AZURE_AI_FOUNDRY_API_VERSION", false, false)],
        live: false,
    },
    Provider { name: "IBM WatsonX", id: "ibm-watsonx", icon: "WatsonxAI", catalog: &["watsonx"], vars: &[v("API Key", "WATSONX_APIKEY", true, true), v("Project ID", "WATSONX_PROJECT_ID", true, false), v("Endpoint URL", "WATSONX_URL", true, false)], live: true },
    Provider {
        name: "OpenRouter",
        id: "openrouter",
        icon: "OpenRouter",
        catalog: &["openrouter"],
        vars: &[v("OpenRouter API Key", "OPENROUTER_API_KEY", true, true), v("Site URL", "OPENROUTER_SITE_URL", false, false), v("App Name", "OPENROUTER_APP_NAME", false, false)],
        live: true,
    },
];

const ENABLED_VAR: &str = "__enabled_models__";
const DISABLED_VAR: &str = "__disabled_models__";
const DEFAULT_LANGUAGE_VAR: &str = "__default_language_model__";
const DEFAULT_EMBEDDING_VAR: &str = "__default_embedding_model__";

fn provider(name: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.name == name || p.id == name)
}

fn var_json(v: &Var) -> Value {
    json!({"variable_name": v.name, "variable_key": v.key, "required": v.required, "is_secret": v.secret, "is_list": false, "options": []})
}

/// The caller's variables by name.
async fn user_vars(st: &AppState, p: &Principal) -> ApiResult<BTreeMap<String, Variable>> {
    Ok(st.store.list_variables(&p.user_id).await?.into_iter().map(|v| (v.name.clone(), v)).collect())
}

fn configured(st: &AppState, prov: &Provider, vars: &BTreeMap<String, Variable>) -> bool {
    prov.vars.iter().filter(|v| v.required).all(|v| vars.contains_key(v.key) || (st.config.env_variable_fallback && std::env::var(v.key).is_ok_and(|x| !x.is_empty())))
}

/// A Generic variable holding JSON.
fn json_var(st: &AppState, vars: &BTreeMap<String, Variable>, name: &str) -> Option<Value> {
    let v = vars.get(name)?;
    serde_json::from_str(&st.crypto.decrypt(&v.value).ok()?).ok()
}

async fn put_json_var(st: &AppState, p: &Principal, vars: &BTreeMap<String, Variable>, name: &str, value: &Value) -> ApiResult<()> {
    let enc = st.crypto.encrypt(&value.to_string()).map_err(|_| ApiError::internal("could not encrypt the value"))?;
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match vars.get(name) {
        Some(existing) => {
            let mut v = existing.clone();
            v.value = enc;
            v.updated_at = ts;
            st.store.update_variable(v).await?;
        }
        None => {
            let v = Variable { id: uuid::Uuid::new_v4().to_string(), name: name.into(), kind: VariableKind::Generic, value: enc, default_fields: vec![], user_id: p.user_id.clone(), is_environment_managed: false, created_at: ts.clone(), updated_at: ts };
            st.store.create_variable(v).await?;
        }
    }
    Ok(())
}

/// `language` / `embedding` -> catalog `mode`.
fn mode_of(model_type: &str) -> &'static str {
    if model_type == "embedding" || model_type == "embeddings" {
        "embedding"
    } else {
        "chat"
    }
}

struct ModelEntry {
    name: String,
    metadata: Value,
}

fn catalog_models(prov: &Provider, model_type: &str, include_deprecated: bool) -> Vec<ModelEntry> {
    let cat = Catalog::bundled();
    let mode = mode_of(model_type);
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut out = vec![];
    let mut seen = HashSet::new();
    for lp in prov.catalog {
        for (key, row) in cat.models_by_provider(lp) {
            if row.mode.as_deref() != Some(mode) {
                continue;
            }
            let name = key.strip_prefix(&format!("{lp}/")).unwrap_or(key).to_owned();
            if !seen.insert(name.clone()) {
                continue;
            }
            let deprecated = row.deprecation_date.as_deref().is_some_and(|d| d <= today.as_str());
            if deprecated && !include_deprecated {
                continue;
            }
            let caps = |c: Capability| cat.supports(key, Some(lp), c);
            out.push(ModelEntry {
                name,
                metadata: json!({
                    "model_type": if mode == "chat" { "llm" } else { "embeddings" },
                    "context_length": row.max_input_tokens.or(row.max_tokens),
                    "max_output_tokens": row.max_output_tokens,
                    "tool_calling": caps(Capability::FunctionCalling),
                    "reasoning": caps(Capability::Reasoning),
                    "vision": caps(Capability::Vision),
                    "deprecated": deprecated,
                    "icon": prov.icon,
                }),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `{provider: {model: enabled}}` overrides from the two variables (disabled wins).
fn overrides(st: &AppState, vars: &BTreeMap<String, Variable>) -> (HashSet<String>, HashSet<String>) {
    let list = |name| json_var(st, vars, name).and_then(|v| v.as_array().cloned()).unwrap_or_default().into_iter().filter_map(|v| v.as_str().map(str::to_owned)).collect::<HashSet<_>>();
    (list(ENABLED_VAR), list(DISABLED_VAR))
}

fn model_key(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// The secret variable holding the API key of a provider (by display name or id), e.g. `OPENAI_API_KEY`.
#[cfg_attr(not(feature = "builtin-components"), allow(dead_code))]
pub(crate) fn api_key_variable(provider: &str) -> Option<&'static str> {
    let p = provider.trim();
    PROVIDERS.iter().find(|x| x.name.eq_ignore_ascii_case(p) || x.id.eq_ignore_ascii_case(p) || x.catalog.iter().any(|c| c.eq_ignore_ascii_case(p))).and_then(|x| x.vars.iter().find(|v| v.secret)).map(|v| v.key)
}

async fn providers() -> Json<Vec<&'static str>> {
    Json(PROVIDERS.iter().map(|p| p.name).collect())
}

async fn descriptors() -> Json<Value> {
    let mut d: Vec<Value> = PROVIDERS.iter().map(|p| json!({"provider_id": p.id, "display_name": p.name, "provider": p.name})).collect();
    d.sort_by_key(|v| v["display_name"].as_str().unwrap_or_default().to_lowercase());
    Json(Value::Array(d))
}

async fn variable_mapping() -> Json<Value> {
    let m: Map<String, Value> = PROVIDERS.iter().map(|p| (p.name.to_owned(), Value::Array(p.vars.iter().map(var_json).collect()))).collect();
    Json(Value::Object(m))
}

#[derive(Deserialize, Default)]
struct ModelsQuery {
    provider: Option<String>,
    model_name: Option<String>,
    model_type: Option<String>,
    tool_calling: Option<bool>,
    reasoning: Option<bool>,
    #[serde(default)]
    include_deprecated: bool,
}

/// `[{provider, provider_id, models: [{model_name, metadata}], num_models, is_configured, is_enabled, live_discovery}]`,
/// default provider first, then configured ones, then by name.
async fn list_models(State(st): State<AppState>, p: Principal, Query(q): Query<ModelsQuery>) -> ApiResult<Json<Value>> {
    let vars = user_vars(&st, &p).await?;
    let model_type = q.model_type.clone().unwrap_or_else(|| "language".into());
    let default_provider = json_var(&st, &vars, if mode_of(&model_type) == "chat" { DEFAULT_LANGUAGE_VAR } else { DEFAULT_EMBEDDING_VAR })
        .and_then(|v| v.get("provider").and_then(Value::as_str).map(str::to_owned));
    let (enabled, disabled) = overrides(&st, &vars);
    let mut rows = vec![];
    for prov in PROVIDERS {
        if q.provider.as_deref().is_some_and(|f| f != prov.name && f != prov.id) {
            continue;
        }
        let is_configured = configured(&st, prov, &vars);
        let models: Vec<Value> = catalog_models(prov, &model_type, q.include_deprecated)
            .into_iter()
            .filter(|m| q.model_name.as_deref().is_none_or(|n| m.name == n))
            .filter(|m| q.tool_calling.is_none_or(|t| m.metadata["tool_calling"] == t))
            .filter(|m| q.reasoning.is_none_or(|r| m.metadata["reasoning"] == r))
            .map(|m| {
                let key = model_key(prov.name, &m.name);
                let on = !disabled.contains(&key) || enabled.contains(&key);
                let mut meta = m.metadata;
                meta["enabled"] = json!(on && is_configured);
                json!({"model_name": m.name, "metadata": meta})
            })
            .collect();
        if models.is_empty() && q.model_name.is_some() {
            continue;
        }
        rows.push((default_provider.as_deref() == Some(prov.name), is_configured, prov.name, json!({
            "provider": prov.name, "provider_id": prov.id, "icon": prov.icon, "num_models": models.len(), "models": models,
            "is_configured": is_configured, "is_enabled": is_configured, "live_discovery": prov.live,
        })));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(b.2)));
    Ok(Json(Value::Array(rows.into_iter().map(|r| r.3).collect())))
}

#[derive(Deserialize, Default)]
struct ProvidersQuery {
    providers: Option<String>,
}

async fn enabled_providers(State(st): State<AppState>, p: Principal, Query(q): Query<ProvidersQuery>) -> ApiResult<Json<Value>> {
    let vars = user_vars(&st, &p).await?;
    let wanted: Option<Vec<String>> = q.providers.map(|s| s.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect());
    let mut status = Map::new();
    let mut enabled = vec![];
    for prov in PROVIDERS {
        if wanted.as_ref().is_some_and(|w| !w.iter().any(|x| x == prov.name || x == prov.id)) {
            continue;
        }
        let ok = configured(&st, prov, &vars);
        status.insert(prov.name.into(), json!(ok));
        if ok {
            enabled.push(prov.name);
        }
    }
    Ok(Json(json!({"enabled_providers": enabled, "provider_status": status})))
}

async fn get_enabled_models(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let vars = user_vars(&st, &p).await?;
    let (enabled, disabled) = overrides(&st, &vars);
    let mut out = Map::new();
    let mut by_type = Map::new();
    for prov in PROVIDERS {
        let is_configured = configured(&st, prov, &vars);
        let mut models = Map::new();
        let mut typed = Map::new();
        for (t, label) in [("language", "llm"), ("embedding", "embeddings")] {
            let mut one = Map::new();
            for m in catalog_models(prov, t, false) {
                let key = model_key(prov.name, &m.name);
                let on = is_configured && (!disabled.contains(&key) || enabled.contains(&key));
                models.insert(m.name.clone(), json!(on));
                one.insert(m.name, json!(on));
            }
            typed.insert(label.into(), Value::Object(one));
        }
        out.insert(prov.name.into(), Value::Object(models));
        by_type.insert(prov.name.into(), Value::Object(typed));
    }
    Ok(Json(json!({"enabled_models": out, "enabled_models_by_type": by_type})))
}

#[derive(Deserialize)]
struct StatusUpdate {
    provider: String,
    model_id: String,
    enabled: bool,
}

async fn set_enabled_models(State(st): State<AppState>, p: Principal, ApiJson(updates): ApiJson<Vec<StatusUpdate>>) -> ApiResult<Json<Value>> {
    let vars = user_vars(&st, &p).await?;
    let (mut enabled, mut disabled) = overrides(&st, &vars);
    for u in &updates {
        let prov = provider(&u.provider).ok_or_else(|| ApiError::bad_request(format!("Unknown provider: {}", u.provider)))?;
        if u.model_id.trim().is_empty() {
            return Err(ApiError::bad_request("model_id must not be empty"));
        }
        let key = model_key(prov.name, &u.model_id);
        if u.enabled {
            disabled.remove(&key);
            enabled.insert(key);
        } else {
            enabled.remove(&key);
            disabled.insert(key);
        }
    }
    let sorted = |s: &HashSet<String>| {
        let mut v: Vec<&String> = s.iter().collect();
        v.sort();
        json!(v)
    };
    put_json_var(&st, &p, &vars, ENABLED_VAR, &sorted(&enabled)).await?;
    put_json_var(&st, &p, &vars, DISABLED_VAR, &sorted(&disabled)).await?;
    Ok(Json(json!({"updated": updates.len()})))
}

#[derive(Deserialize, Default)]
struct TypeQuery {
    model_type: Option<String>,
}

fn default_var(t: Option<&str>) -> ApiResult<&'static str> {
    match t.unwrap_or("language") {
        "language" => Ok(DEFAULT_LANGUAGE_VAR),
        "embedding" => Ok(DEFAULT_EMBEDDING_VAR),
        other => Err(ApiError::bad_request(format!("model_type must be 'language' or 'embedding', got '{other}'"))),
    }
}

async fn get_default(State(st): State<AppState>, p: Principal, Query(q): Query<TypeQuery>) -> ApiResult<Json<Value>> {
    let name = default_var(q.model_type.as_deref())?;
    let vars = user_vars(&st, &p).await?;
    let v = json_var(&st, &vars, name).filter(|v| ["model_name", "provider", "model_type"].iter().all(|k| v.get(k).is_some()));
    Ok(Json(json!({"default_model": v})))
}

#[derive(Deserialize)]
struct DefaultBody {
    model_name: String,
    provider: String,
    model_type: String,
}

async fn set_default(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<DefaultBody>) -> ApiResult<Json<Value>> {
    let name = default_var(Some(&b.model_type))?;
    let prov = provider(&b.provider).ok_or_else(|| ApiError::bad_request(format!("Unknown provider: {}", b.provider)))?;
    if b.model_name.trim().is_empty() {
        return Err(ApiError::bad_request("model_name must not be empty"));
    }
    let vars = user_vars(&st, &p).await?;
    let value = json!({"model_name": b.model_name, "provider": prov.name, "model_type": b.model_type});
    put_json_var(&st, &p, &vars, name, &value).await?;
    Ok(Json(json!({"default_model": value})))
}

async fn delete_default(State(st): State<AppState>, p: Principal, Query(q): Query<TypeQuery>) -> ApiResult<Json<Value>> {
    let name = default_var(q.model_type.as_deref())?;
    if let Some(v) = st.store.get_variable_by_name(&p.user_id, name).await? {
        st.store.delete_variable(&p.user_id, &v.id).await?;
    }
    Ok(Json(json!({"default_model": null})))
}

/// The `options` of the `model` ModelInput dropdown: enabled models of configured providers.
async fn options(st: &AppState, p: &Principal, model_type: &str) -> ApiResult<Json<Value>> {
    let vars = user_vars(st, p).await?;
    let (enabled, disabled) = overrides(st, &vars);
    let mut out = vec![];
    for prov in PROVIDERS.iter().filter(|prov| configured(st, prov, &vars)) {
        for m in catalog_models(prov, model_type, false) {
            let key = model_key(prov.name, &m.name);
            if disabled.contains(&key) && !enabled.contains(&key) {
                continue;
            }
            out.push(json!({"name": m.name, "provider": prov.name, "icon": prov.icon, "metadata": m.metadata}));
        }
    }
    Ok(Json(Value::Array(out)))
}

async fn language_options(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    options(&st, &p, "language").await
}

async fn embedding_options(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    options(&st, &p, "embedding").await
}
