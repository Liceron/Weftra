//! Helpers shared by the `Knowledge` family and the `KnowledgeBase` component (compiled into both modules with `#[path]`).

#![allow(dead_code)]

use nexura_core::Filter;
use weftra_core::value::Table;
use weftra_core::wire::{FrontendNode, Maybe};
use weftra_core::{ComponentContext, ComponentError};
use serde_json::{json, Map, Value};

use crate::util::*;
use nexura_knowledge::SearchRequest;

pub(crate) fn set_options(node: &mut FrontendNode, field: &str, options: Vec<String>) {
    if let Some(f) = node.field_mut(field) {
        let current = match &f.value {
            Maybe::Value(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        if !current.as_ref().is_some_and(|c| options.contains(c)) {
            f.value = Maybe::Value(Value::Null);
        }
        f.options = Maybe::Value(json!(options));
    }
}

/// Parse `metadata_filter`: a JSON object whose values are matched exactly (arrays are OR-of-values).
pub(crate) fn metadata_filter(raw: &str) -> Option<Filter> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let o = v.as_object()?;
    let parts: Vec<Filter> = o
        .iter()
        .map(|(k, v)| {
            let field = format!("metadata.{k}");
            match v {
                Value::Array(a) => Filter::In { field, values: a.clone() },
                other => Filter::eq(field, other.clone()),
            }
        })
        .collect();
    (!parts.is_empty()).then(|| Filter::and(parts))
}

/// Retrieve rows from `kb` collection `(workspace, collection)` as Langflow's table.
pub(crate) async fn retrieve_rows(ctx: &ComponentContext, kb: &nexura_knowledge::KnowledgeBase, workspace: &str, collection: &str) -> Result<Table, ComponentError> {
    let k = int_or(ctx, "top_k", 5)?.max(1) as usize;
    let include_metadata = bool_or(ctx, "include_metadata", true)?;
    let include_embeddings = bool_or(ctx, "include_embeddings", false)?;
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    match opt(ctx, "search_query")? {
        Some(q) => {
            let mut req = SearchRequest::new(workspace, collection, q).with_top_k(k);
            if let Some(f) = opt(ctx, "metadata_filter")?.as_deref().and_then(metadata_filter) {
                req = req.with_filter(f);
            }
            for h in kb.search(&req, &exec_ctx(ctx)).await.map_err(nx)? {
                let mut row = Map::new();
                row.insert("content".into(), json!(h.text));
                row.insert("_score".into(), json!(h.score));
                if include_metadata {
                    for (mk, mv) in &h.metadata {
                        // caller metadata is nested under `metadata`; surface it flat like Langflow's chunk metadata
                        match (mk.as_str(), mv) {
                            ("metadata", Value::Object(inner)) => row.extend(inner.clone()),
                            _ => {
                                row.insert(mk.clone(), mv.clone());
                            }
                        }
                    }
                    row.insert("title".into(), json!(h.title));
                    row.insert("document_id".into(), json!(h.document_id));
                    row.insert("chunk_index".into(), json!(h.chunk_index));
                }
                if include_embeddings {
                    row.insert("_embeddings".into(), Value::Null);
                }
                rows.push(row);
            }
        }
        None => {
            for d in kb.list_documents(workspace, collection).into_iter().take(k) {
                let mut row = Map::new();
                row.insert("content".into(), json!(d.text));
                if include_metadata {
                    for (mk, mv) in &d.metadata {
                        row.insert(mk.clone(), mv.clone());
                    }
                    row.insert("title".into(), json!(d.title));
                    row.insert("document_id".into(), json!(d.document_id));
                }
                rows.push(row);
            }
        }
    }
    ctx.set_status(json!(format!("{} results", rows.len())));
    Ok(Table::from_rows(rows))
}

