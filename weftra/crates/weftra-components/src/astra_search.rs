//! AstraDB component extras that the `nexura-astra` vector store trait cannot express: the embedding-model picker,
//! hybrid search (`findAndRerank` with `$hybrid`), the metadata filter dict, the score threshold and
//! `deletion_field` (a `deleteMany` before ingestion).
//!
//! The hybrid / delete request bodies follow the Astra DB Data API reference (`findAndRerank`, `deleteMany`); they are
//! exercised against a scripted transport only, not a live database. Hybrid search needs a collection created with
//! lexical and rerank enabled (the store crate creates plain vector collections), so it works on existing hybrid
//! collections.

use std::sync::Arc;

use nexura_core::http::{safe_error_snippet, HttpRequest, Method};
use nexura_core::{Document, EmbeddingModel, ExecutionContext, Filter};
use weftra_core::{ComponentContext, ComponentError, FlowValue};
use nexura_llm::ProviderOptions;
use serde_json::{json, Map, Value};

use crate::models::parse_model_value;
use crate::options::BuiltinOptions;
use crate::util::*;
use crate::vectorstores_remote::{required, required_secret};

/// Whether the node asks for hybrid (vector + lexical, reranked) search.
pub(crate) fn hybrid_selected(ctx: &ComponentContext) -> Result<bool, ComponentError> {
    Ok(opt(ctx, "search_method")?.is_some_and(|m| m.eq_ignore_ascii_case("hybrid search")))
}

/// The embeddings of an AstraDB node without a connected `Embeddings` handle: the `embedding_model` picker value
/// (`[{"name", "provider"}]`) built the way the `EmbeddingModel` component does, with the node's `api_key` override.
pub(crate) fn picked_embeddings(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
    let (provider, model) = match ctx.input("embedding_model").map(FlowValue::to_json_value) {
        Some(v) => parse_model_value(&v),
        None => (None, None),
    };
    if let Some(r) = opts.override_embeddings(ctx, model.as_deref().unwrap_or_default()) {
        return r;
    }
    let Some(model) = model else {
        return Err(ComponentError::build("Select an embedding model (Astra Vectorize collections are not supported)"));
    };
    let provider = provider.unwrap_or_else(|| "OpenAI".to_owned()).to_ascii_lowercase();
    let mut popts = ProviderOptions::new();
    popts.api_key = secret_opt(ctx, "api_key");
    opts.models.init_embedding_model(&format!("{provider}:{model}"), &popts).map_err(nx)
}

/// The `advanced_search_filter` dict as a metadata filter (values match exactly, arrays match any value).
pub(crate) fn search_filter(ctx: &ComponentContext) -> Result<Option<Filter>, ComponentError> {
    let raw = match ctx.input("advanced_search_filter").map(FlowValue::to_json_value) {
        Some(Value::Object(o)) => o,
        Some(Value::String(s)) if !s.trim().is_empty() => match serde_json::from_str::<Value>(&s) {
            Ok(Value::Object(o)) => o,
            _ => return Err(ComponentError::build("Search Metadata Filter must be a JSON object")),
        },
        _ => return Ok(None),
    };
    let parts: Vec<Filter> = raw
        .into_iter()
        .map(|(k, v)| match v {
            Value::Array(a) => Filter::In { field: k, values: a },
            other => Filter::eq(k, other),
        })
        .collect();
    Ok((!parts.is_empty()).then(|| Filter::and(parts)))
}

fn endpoint_url(ctx: &ComponentContext, collection: &str) -> Result<String, ComponentError> {
    let endpoint = required(ctx, "api_endpoint", "Astra DB API Endpoint")?;
    let keyspace = opt(ctx, "keyspace")?.unwrap_or_else(|| "default_keyspace".to_owned());
    Ok(format!("{}/api/json/v1/{keyspace}/{collection}", endpoint.trim_end_matches('/')))
}

async fn command(opts: &BuiltinOptions, ctx: &ComponentContext, collection: &str, body: Value) -> Result<Value, ComponentError> {
    let token = required_secret(ctx, "token", "Astra DB Application Token")?;
    let req = HttpRequest::new(Method::Post, endpoint_url(ctx, collection)?).header("accept", "application/json").header("Token", token.clone()).json(&body);
    let resp = opts.transport_or_default().send(req).await.map_err(nx)?;
    let status = resp.status;
    let text = resp.text().await.map_err(nx)?;
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if let Some(first) = parsed.get("errors").and_then(Value::as_array).and_then(|a| a.first()) {
        let msg = first.get("message").and_then(Value::as_str).unwrap_or("");
        return Err(ComponentError::build(format!("Astra DB: {}", safe_error_snippet(msg, &[&token]))));
    }
    if !(200..300).contains(&status) {
        return Err(ComponentError::build(format!("Astra DB: HTTP {status}: {}", safe_error_snippet(&text, &[&token]))));
    }
    Ok(parsed)
}

/// Hybrid search: the query's vector plus lexical terms (`lexical_terms`, else the query), reranked by the
/// collection's reranking service. The best `k` documents.
pub(crate) async fn hybrid_search(opts: &BuiltinOptions, ctx: &ComponentContext, embeddings: &Arc<dyn EmbeddingModel>, collection: &str, query: &str, k: usize, filter: Option<&Filter>) -> Result<Vec<Document>, ComponentError> {
    let vector = embeddings.embed_query(query, &ExecutionContext::new()).await.map_err(nx)?;
    let lexical = opt(ctx, "lexical_terms")?.unwrap_or_else(|| query.to_owned());
    let mut find = json!({
        "sort": {"$hybrid": {"$vector": vector, "$lexical": lexical}},
        "projection": {"text": 1, "metadata": 1},
        "options": {"limit": k, "hybridLimits": {"$vector": k * 2, "$lexical": k * 2}, "includeScores": true},
        "rerankQuery": query,
    });
    if let Some(f) = filter {
        let f = nexura_astra::to_astra_filter(f).map_err(nx)?;
        if let Some(f) = f.filter(|f| f.as_object().is_some_and(|o| !o.is_empty())) {
            find["filter"] = f;
        }
    }
    let resp = command(opts, ctx, collection, json!({"findAndRerank": find})).await?;
    let docs = resp.pointer("/data/documents").and_then(Value::as_array).ok_or_else(|| ComponentError::build("Astra DB: the hybrid search response has no data.documents"))?;
    let reranker = opt(ctx, "reranker")?;
    ctx.set_status(json!(format!("hybrid search: {} results{}", docs.len(), reranker.map(|r| format!(" (reranker {r})")).unwrap_or_default())));
    Ok(docs
        .iter()
        .map(|d| {
            let mut doc = Document::new(d.get("text").and_then(Value::as_str).unwrap_or_default().to_owned());
            if let Some(Value::Object(m)) = d.get("metadata") {
                doc.metadata = m.clone();
            }
            doc
        })
        .collect())
}

/// `deletion_field`: delete the documents whose metadata value of that field matches one of the new documents' values.
pub(crate) async fn delete_by_field(opts: &BuiltinOptions, ctx: &ComponentContext, collection: &str, field: &str, metadata: &[Map<String, Value>]) -> Result<(), ComponentError> {
    let mut values: Vec<Value> = Vec::new();
    for m in metadata {
        if let Some(v) = m.get(field).filter(|v| !v.is_null()) {
            if !values.contains(v) {
                values.push(v.clone());
            }
        }
    }
    if values.is_empty() {
        return Ok(());
    }
    let path = format!("metadata.{}", field.replace('&', "&&"));
    command(opts, ctx, collection, json!({"deleteMany": {"filter": {path: {"$in": values}}}})).await?;
    Ok(())
}
