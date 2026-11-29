//! `KnowledgeBase`: retrieval from the knowledge base the host provides (`BuiltinOptions::with_knowledge_base`),
//! as a results table or as a `search_knowledge` agent tool.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::DynTool;
use weftra_core::value::Table;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_knowledge::{SearchKnowledgeTool, SearchRequest};
use serde_json::{json, Map, Value};

use crate::options::BuiltinOptions;

#[allow(clippy::duplicate_mod)]
#[path = "ext_c/kbutil.rs"]
mod kbutil;
use crate::util::*;

/// `KnowledgeBase`: search the host's knowledge base.
pub struct KnowledgeBaseComponent {
    opts: BuiltinOptions,
}

impl KnowledgeBaseComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for KnowledgeBaseComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("KnowledgeBase", "Knowledge Base", "files_and_knowledge")
            .icon("download")
            .description("Search and retrieve data from the knowledge base configured on the server.")
            .input(InputSpec::dropdown("knowledge_base", "Knowledge", &[]).real_time_refresh().attr("refresh_button", json!(true)).info("Select the knowledge to load data from. Without a selection the knowledge base the host supplies is searched (`workspace_id` / `collection_id`)."))
            .input(InputSpec::new("mode", "Mode", InputKind::Tab { options: vec!["Ingest".into(), "Retrieve".into()] }).value(json!("Retrieve")).real_time_refresh().tool_mode().hidden())
            .input(InputSpec::str("workspace_id", "Workspace ID").value(json!("default")).advanced())
            .input(InputSpec::str("collection_id", "Collection ID").info("Knowledge base collection to search (host-supplied knowledge base)."))
            .input(InputSpec::new("search_query", "Search Query", InputKind::Query).with_input_types(&["Message"]).tool_mode())
            .input(InputSpec::int("top_k", "Top K Results").value(json!(5)))
            .input(InputSpec::bool("include_metadata", "Include Metadata").value(json!(true)))
            .input(InputSpec::bool("include_embeddings", "Include Embeddings").value(json!(false)).advanced().info("Accepted for parity; embeddings are not exposed, the column is null."))
            .input(InputSpec::message_text("metadata_filter", "Metadata Filter").advanced().info("Optional JSON object of user-metadata key/value pairs; arrays match any value."))
            .output(OutputDef::new("retrieve_data", "Results", &["Table"]).method("retrieve_data").info("Returns the matching chunks of the selected collection."))
            .output(OutputDef::new("tool", "Search Tool", &["Tool"]).method("build_tool").no_tool())
    }

    async fn update_build_config_for(&self, node: &mut weftra_core::wire::FrontendNode, field: &str, _value: &Value, rctx: &weftra_core::RefreshContext) -> Result<(), ComponentError> {
        if field.is_empty() || field == "knowledge_base" {
            if let Some(reg) = self.opts.knowledge_registry.clone() {
                if let Ok(list) = reg.list(rctx.user()).await {
                    kbutil::set_options(node, "knowledge_base", list.into_iter().map(|k| k.name).collect());
                }
            }
        }
        Ok(())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        // a named knowledge base of the host registry (spec 10, 1.5); retrieval only (the `tool` output needs the host-supplied base)
        if output != "tool" {
            if let (Some(reg), Some(name)) = (self.opts.knowledge_registry.clone(), opt(ctx, "knowledge_base")?) {
                let kb = reg.get(ctx.user_id(), &name).await?;
                let table = kbutil::retrieve_rows(ctx, &kb, &crate::options::kb_workspace(ctx.user_id()), &name).await?;
                return Ok(FlowValue::Table(table));
            }
        }
        let kb = self.opts.knowledge.clone().ok_or_else(|| ComponentError::build("No knowledge base is configured on this server"))?;
        let workspace = opt(ctx, "workspace_id")?.unwrap_or_else(|| "default".to_owned());
        let collection = opt(ctx, "collection_id")?.ok_or_else(|| ComponentError::build("Collection ID is required"))?;
        let k = int_or(ctx, "top_k", 5)?.max(1) as usize;
        if output == "tool" {
            let tool: DynTool = Arc::new(SearchKnowledgeTool::new(kb, workspace, collection).with_top_k(k));
            return Ok(FlowValue::Tools(vec![tool]));
        }
        let Some(query) = opt(ctx, "search_query")? else {
            return Ok(FlowValue::Table(Table::from_rows(vec![])));
        };
        let include_metadata = bool_or(ctx, "include_metadata", true)?;
        let hits = kb.search(&SearchRequest::new(workspace, collection, query).with_top_k(k), &exec_ctx(ctx)).await.map_err(nx)?;
        let rows: Vec<Map<String, Value>> = hits
            .iter()
            .map(|h| {
                let mut row = Map::new();
                row.insert("title".into(), json!(h.title));
                row.insert("text".into(), json!(h.text));
                row.insert("score".into(), json!(h.score));
                if include_metadata {
                    row.insert("document_id".into(), json!(h.document_id));
                    row.insert("chunk_id".into(), json!(h.chunk_id));
                    row.insert("chunk_index".into(), json!(h.chunk_index));
                }
                row
            })
            .collect();
        ctx.set_status(json!(format!("{} results", rows.len())));
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}
