//! `Knowledge` (modes Ingest / Retrieve), `KnowledgeIngestion` (legacy, Ingest) and `MemoryBase`, over the host
//! traits `KnowledgeRegistry` and `MemoryBaseRegistry` (spec 10, 1.6.0). The server implements the registries; tests
//! use the in-memory ones.
//!
//! Retrieve rows follow Langflow: `content`, `_score` (only with a query), the chunk metadata (when
//! `include_metadata`) and `_embeddings` (`include_embeddings` is accepted, embeddings are not exposed by
//! `nexura-knowledge`, the column is `null`). An empty query lists the first `top_k` stored chunks without a score.

use async_trait::async_trait;
use weftra_core::value::{Data, Table};
use weftra_core::wire::{FrontendNode, Maybe};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use crate::options::{kb_workspace, BuiltinOptions, KbColumnConfig};
use crate::util::*;

use super::kbutil::{retrieve_rows, set_options};
use weftra_core::RefreshContext;

pub(crate) const MODE_INGEST: &str = "Ingest";
pub(crate) const MODE_RETRIEVE: &str = "Retrieve";

/// Ingest-only and retrieve-only input names (Langflow's `mode_config`).
const INGEST_FIELDS: &[&str] = &["input_df", "column_config", "chunk_size", "api_key", "allow_duplicates", "metadata_json"];
const RETRIEVE_FIELDS: &[&str] = &["search_query", "top_k", "include_metadata", "include_embeddings", "metadata_filter"];

fn is_retrieve(mode: &str) -> bool {
    mode.contains("Retrieve")
}

/// Which of the three components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeKind {
    /// `Knowledge` (mode tab).
    Unified,
    /// `KnowledgeIngestion` (legacy, Ingest only).
    Ingestion,
}

/// `Knowledge` and `KnowledgeIngestion`.
pub struct KnowledgeComponent {
    opts: BuiltinOptions,
    kind: KnowledgeKind,
}

impl KnowledgeComponent {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: KnowledgeKind) -> Self {
        Self { opts, kind }
    }

    fn mode(&self, ctx: &ComponentContext) -> Result<String, ComponentError> {
        Ok(match self.kind {
            KnowledgeKind::Ingestion => MODE_INGEST.to_owned(),
            KnowledgeKind::Unified => opt(ctx, "mode")?.unwrap_or_else(|| MODE_INGEST.to_owned()),
        })
    }
}

fn kb_default_config() -> Value {
    json!([{"column_name": "text", "vectorize": true, "identifier": true}])
}

fn column_table_schema() -> Value {
    json!([
        {"name": "column_name", "display_name": "Column Name", "type": "str", "description": "Name of the column in the source DataFrame", "edit_mode": "inline"},
        {"name": "vectorize", "display_name": "Vectorize", "type": "boolean", "description": "Create embeddings for this column", "default": false, "edit_mode": "inline"},
        {"name": "identifier", "display_name": "Identifier", "type": "boolean", "description": "Use this column as unique identifier", "default": false, "edit_mode": "inline"}
    ])
}

fn ingest_output() -> OutputDef {
    OutputDef::new("dataframe_output", "Results", &["JSON"]).method("build_kb_info")
}

fn retrieve_output() -> OutputDef {
    OutputDef::new("retrieve_data", "Results", &["Table"]).method("retrieve_data").info("Returns the data from the selected knowledge base.")
}

#[async_trait]
impl Component for KnowledgeComponent {
    fn template(&self) -> ComponentTemplate {
        let unified = self.kind == KnowledgeKind::Unified;
        let (key, display, desc) = if unified {
            ("Knowledge", "Knowledge", "Ingest into or retrieve from a Langflow knowledge base.")
        } else {
            ("KnowledgeIngestion", "Knowledge Ingestion", "Create or update knowledge in Langflow.")
        };
        let mut t = ComponentTemplate::new(key, display, "files_and_knowledge")
            .icon(if unified { "database" } else { "upload" })
            .description(desc)
            .with_dynamic_outputs()
            .input(InputSpec::dropdown("knowledge_base", "Knowledge", &[]).required().real_time_refresh().attr("refresh_button", json!(true)).info("Select the knowledge to load data from."))
            .input(InputSpec::new("mode", "Mode", InputKind::Tab { options: vec![MODE_INGEST.into(), MODE_RETRIEVE.into()] }).value(json!(MODE_INGEST)).real_time_refresh().tool_mode().info("Switch between writing new data into the knowledge base and querying it."))
            .input(InputSpec::handle("input_df", "Input", &["Message", "Data", "JSON", "DataFrame", "Table"]).required().info("Table with all original columns (already chunked / processed). Accepts Message, Data, or DataFrame. If Message or Data is provided, it is converted to a DataFrame automatically."))
            .input({ let mut c = InputSpec::table("column_config", "Column Configuration").required().info("Configure column behavior for the knowledge base.").value(kb_default_config()); c = c.attr("table_schema", column_table_schema()); c })
            .input(InputSpec::int("chunk_size", "Chunk Size").value(json!(1000)).advanced().info("Batch size for processing embeddings"))
            .input(InputSpec::secret("api_key", "Embedding Provider API Key").advanced().info("Overrides global provider settings. Leave blank to use your pre-configured API Key."))
            .input(InputSpec::bool("allow_duplicates", "Allow Duplicates").value(json!(false)).advanced().info("Allow duplicate rows in the knowledge base"))
            .input(InputSpec::str("metadata_json", "Metadata").advanced().info("Optional JSON object of user metadata applied to every chunk produced by this run (e.g. {\"tag\": \"invoice\", \"year\": \"2026\"}). Malformed JSON is ignored rather than failing the run."))
            .input(InputSpec::message_text("search_query", "Search Query").tool_mode().hidden().info("Optional search query to filter knowledge base data."))
            .input(InputSpec::int("top_k", "Top K Results").value(json!(5)).advanced().hidden().info("Number of top results to return from the knowledge base."))
            .input(InputSpec::bool("include_metadata", "Include Metadata").value(json!(true)).hidden().info("Whether to include all metadata in the output. If false, only content is returned."))
            .input(InputSpec::bool("include_embeddings", "Include Embeddings").value(json!(false)).advanced().hidden().info("Whether to include embeddings in the output. Only applicable if 'Include Metadata' is enabled."))
            .input(InputSpec::message_text("metadata_filter", "Metadata Filter").advanced().hidden().info("Optional JSON object of user-metadata key/value pairs. Only chunks whose metadata matches every key are returned (e.g. {\"tag\": \"invoice\"} or {\"tag\": [\"invoice\", \"audit\"]} for OR-of-values)."));
        t = if unified { t.output(ingest_output()).output(retrieve_output()) } else { t.output(ingest_output()) };
        t
    }

    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if self.kind == KnowledgeKind::Unified && field == "mode" {
            let retrieve = is_retrieve(value.as_str().unwrap_or(MODE_INGEST));
            for f in INGEST_FIELDS {
                if let Some(x) = node.field_mut(f) {
                    x.show = (!retrieve).into();
                }
            }
            for f in RETRIEVE_FIELDS {
                if let Some(x) = node.field_mut(f) {
                    x.show = retrieve.into();
                }
            }
        }
        Ok(())
    }

    async fn update_build_config_for(&self, node: &mut FrontendNode, field: &str, value: &Value, rctx: &RefreshContext) -> Result<(), ComponentError> {
        self.update_build_config(node, field, value)?;
        if field.is_empty() || field == "knowledge_base" {
            if let Some(reg) = self.opts.knowledge_registry.clone() {
                if let Ok(list) = reg.list(rctx.user()).await {
                    set_options(node, "knowledge_base", list.into_iter().map(|k| k.name).collect());
                }
            }
        }
        Ok(())
    }

    fn update_outputs(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if self.kind == KnowledgeKind::Unified && field == "mode" {
            let o = if is_retrieve(value.as_str().unwrap_or(MODE_INGEST)) { retrieve_output() } else { ingest_output() };
            node.outputs = Maybe::Value(vec![o.to_output_spec()]);
        }
        Ok(())
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let reg = self.opts.knowledge_registry.clone().ok_or_else(|| ComponentError::build("No knowledge registry is configured on this server"))?;
        let name = opt(ctx, "knowledge_base")?.ok_or_else(|| ComponentError::build("Select a knowledge base"))?;
        let user = ctx.user_id();
        if is_retrieve(&self.mode(ctx)?) {
            let kb = reg.get(user, &name).await?;
            return Ok(FlowValue::Table(retrieve_rows(ctx, &kb, &kb_workspace(user), &name).await?));
        }
        // ---- ingest ----
        let input = ctx.input("input_df").ok_or_else(|| ComponentError::MissingInput("input_df".into()))?;
        let rows = data_items(input)?;
        let config = column_config(ctx)?;
        if config.is_empty() {
            return Err(ComponentError::build("Column configuration cannot be empty"));
        }
        if let Some(first) = rows.first() {
            for c in &config {
                if !first.data.contains_key(&c.column_name) && c.column_name != "text" {
                    let mut cols: Vec<&String> = first.data.keys().collect();
                    cols.sort();
                    return Err(ComponentError::build(format!("Column '{}' not found in DataFrame. Available columns: {cols:?}", c.column_name)));
                }
            }
        }
        // user metadata stamped on every row
        let stamp = opt(ctx, "metadata_json")?.and_then(|m| serde_json::from_str::<Value>(&m).ok()).and_then(|v| v.as_object().cloned());
        let rows: Vec<Data> = rows
            .into_iter()
            .map(|mut d| {
                if let Some(s) = &stamp {
                    for (k, v) in s {
                        d.data.insert(k.clone(), v.clone());
                    }
                }
                d
            })
            .collect();
        let report = reg.ingest(user, &name, rows, config.clone(), int_or(ctx, "chunk_size", 1000)?.max(1) as usize, bool_or(ctx, "allow_duplicates", false)?).await?;
        ctx.set_status(json!(format!("KB {} saved: {} chunks, {} rows skipped", report.knowledge_base, report.chunks, report.skipped_duplicates)));
        let mut m = Map::new();
        m.insert("kb_name".into(), json!(report.knowledge_base));
        m.insert("rows".into(), json!(report.rows));
        m.insert("chunks_created".into(), json!(report.chunks));
        m.insert("skipped".into(), json!(report.skipped_duplicates));
        m.insert("config_columns".into(), json!(config.len()));
        m.insert("timestamp".into(), json!(chrono::Utc::now().to_rfc3339()));
        Ok(FlowValue::Data(Data::from_map(m)))
    }
}

/// `column_config` rows (a table of `{column_name, vectorize, identifier}`; the flags may be strings).
fn column_config(ctx: &ComponentContext) -> Result<Vec<KbColumnConfig>, ComponentError> {
    let v = match ctx.input("column_config") {
        Some(v) => v.to_json_value(),
        None => kb_default_config(),
    };
    let flag = |x: Option<&Value>| match x {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        _ => false,
    };
    Ok(v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    let name = r.get("column_name")?.as_str()?.to_owned();
                    Some(KbColumnConfig { column_name: name, vectorize: flag(r.get("vectorize")), identifier: flag(r.get("identifier")) })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// `MemoryBase`: retrieve long-term memory from a memory base attached to the flow.
pub struct MemoryBaseComponent {
    opts: BuiltinOptions,
}

impl MemoryBaseComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for MemoryBaseComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("MemoryBase", "Memory Base", "files_and_knowledge")
            .icon("brain")
            .description("Retrieve long-term memory from a Memory Base attached to this workflow. When 'Filter by Session' is off, queries run across all sessions.")
            .input(InputSpec::dropdown("memory_base", "Memory Base", &[]).required().real_time_refresh().attr("refresh_button", json!(true)).info("Memory Base whose captured conversation history will be searched."))
            .input(InputSpec::message_text("search_query", "Search Query").tool_mode().info("Query used for semantic retrieval against the memory base."))
            .input(InputSpec::int("top_k", "Top K Results").value(json!(5)).advanced().info("Number of top results to return."))
            .input(InputSpec::bool("include_metadata", "Include Metadata").value(json!(true)).advanced().info("Include chunk metadata (session_id, sender, timestamp, ...) on each row."))
            .input(InputSpec::bool("filter_by_session", "Filter by Session").value(json!(true)).advanced().info("If enabled, only memories from the current session will be retrieved. Disable to allow retrieval across every session ingested into this Memory Base (useful for cross-conversation recall)."))
            .output(OutputDef::new("retrieve_data", "Results", &["Table"]).method("retrieve_memory").info("Returns matching memory chunks. Scoped to the current session by default; turn 'Filter by Session' off to retrieve across sessions."))
    }

    async fn update_build_config_for(&self, node: &mut FrontendNode, field: &str, _value: &Value, rctx: &RefreshContext) -> Result<(), ComponentError> {
        if field.is_empty() || field == "memory_base" {
            if let Some(reg) = self.opts.memory_bases.clone() {
                if let Ok(list) = reg.list(rctx.user(), rctx.flow_id.as_deref()).await {
                    let mut names: Vec<String> = list.into_iter().map(|m| m.name).collect();
                    names.sort();
                    set_options(node, "memory_base", names);
                }
            }
        }
        Ok(())
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let reg = self.opts.memory_bases.clone().ok_or_else(|| ComponentError::build("No memory base registry is configured on this server"))?;
        let selected = opt(ctx, "memory_base")?.ok_or_else(|| ComponentError::build("Select a memory base"))?;
        let user = ctx.user_id();
        let flow = ctx.flow_id();
        let flow = (!flow.is_empty()).then_some(flow);
        let infos = reg.list(user, flow).await?;
        let info = infos.iter().find(|m| m.name == selected || m.id == selected).ok_or_else(|| ComponentError::build(format!("Memory Base '{selected}' is not attached to this flow.")))?;
        let query = opt(ctx, "search_query")?.unwrap_or_default();
        let k = int_or(ctx, "top_k", 5)?.max(1) as usize;
        let session = if bool_or(ctx, "filter_by_session", true)? { Some(ctx.session_id().to_owned()).filter(|s| !s.is_empty()) } else { None };
        let hits = reg.search(user, &info.id, &query, k, session.as_deref()).await?;
        let include = bool_or(ctx, "include_metadata", true)?;
        let rows: Vec<Map<String, Value>> = hits
            .iter()
            .map(|d| {
                let mut row = Map::new();
                row.insert("content".into(), json!(d.get_text()));
                if include {
                    for (k, v) in &d.data {
                        if *k != d.text_key {
                            row.insert(k.clone(), v.clone());
                        }
                    }
                }
                row
            })
            .collect();
        ctx.set_status(json!(format!("{} memories", rows.len())));
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

/// Register the knowledge components.
pub(crate) fn register(r: &mut weftra_core::ComponentRegistry, opts: &BuiltinOptions) {
    r.register(KnowledgeComponent::new(opts.clone(), KnowledgeKind::Unified))
        .register(KnowledgeComponent::new(opts.clone(), KnowledgeKind::Ingestion))
        .register(MemoryBaseComponent::new(opts.clone()));
}
