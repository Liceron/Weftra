//! `search_knowledge` as a `nexura_core::Tool` for agents.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{NexuraError, Result, Tool, ToolContext, ToolEffect, ToolOutput, ToolSpec};
use serde_json::{json, Value};

use crate::kb::KnowledgeBase;
use crate::search::SearchRequest;

/// Searches one collection and returns `{"context": "[n] title: snippet\n\n...", "citations": [...]}`.
///
/// The context lines match the Python `create_hybrid_search_tool`; `citations` are the
/// [`crate::Citation`] objects of the hits. The tool is read-only (`ToolEffect::Pure`).
pub struct SearchKnowledgeTool {
    kb: Arc<KnowledgeBase>,
    workspace_id: String,
    collection_id: String,
    name: String,
    top_k: usize,
}

impl SearchKnowledgeTool {
    /// Tool named `search_knowledge` returning 5 hits.
    pub fn new(kb: Arc<KnowledgeBase>, workspace_id: impl Into<String>, collection_id: impl Into<String>) -> Self {
        Self { kb, workspace_id: workspace_id.into(), collection_id: collection_id.into(), name: "search_knowledge".into(), top_k: 5 }
    }

    /// Rename the tool.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Default number of hits.
    pub fn with_top_k(mut self, top_k: usize) -> Self {
        self.top_k = top_k;
        self
    }
}

#[async_trait]
impl Tool for SearchKnowledgeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            self.name.clone(),
            "Search the workspace knowledge base; returns context with citations.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What to look for."},
                    "top_k": {"type": "integer", "minimum": 1, "description": "Maximum number of passages (default and cap are configured by the host)."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        )
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Pure
    }

    fn tags(&self) -> Vec<String> {
        vec![format!("knowledge:{}", self.collection_id)]
    }

    async fn call(&self, arguments: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or_else(|| NexuraError::ToolValidation { tool: self.name.clone(), message: "'query' must be a non-empty string".into() })?;
        let top_k = match arguments.get("top_k") {
            None | Some(Value::Null) => self.top_k,
            Some(v) => v
                .as_u64()
                .filter(|n| *n >= 1)
                .ok_or_else(|| NexuraError::ToolValidation { tool: self.name.clone(), message: "'top_k' must be a positive integer".into() })? as usize,
        };
        let hits = self.kb.search(&SearchRequest::new(&self.workspace_id, &self.collection_id, query).with_top_k(top_k), &ctx.exec).await?;
        let context = hits.iter().map(|h| format!("{} {}: {}", h.citation.citation_id, h.title, h.snippet)).collect::<Vec<_>>().join("\n\n");
        let citations: Vec<&crate::Citation> = hits.iter().map(|h| &h.citation).collect();
        Ok(ToolOutput::json(json!({ "context": context, "citations": citations })))
    }
}
