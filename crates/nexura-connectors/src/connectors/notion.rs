//! Notion API connector (internal integration token).
//! Docs: <https://developers.notion.com/reference/intro> (`Notion-Version: 2022-06-28`).

use async_trait::async_trait;
use nexura_core::http::Method;
use serde_json::{json, Value};

use crate::connector::{Call, Connector, OpDef};
use crate::error::Result;
use crate::http::{result_data, safe_id};
use crate::pagination::pick_cursor;
use crate::params::{Field, Item, ParamSpec, Params};
use crate::rest::{api, ApiReq, RestSpec};

/// Notion connector.
pub struct NotionConnector {
    ops: Vec<OpDef>,
}

impl Default for NotionConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl NotionConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![
                OpDef::read(
                    "query_database",
                    "Query a database with cursor pagination",
                    ParamSpec::new(vec![
                        Field::string("database_id").range(1, 64).required(),
                        Field::object("filter"),
                        Field::integer("page_size").range(1, 100).default(json!(50)),
                        Field::string("start_cursor"),
                        Field::string("cursor"),
                    ]),
                ),
                OpDef::read("get_page", "Retrieve a page", ParamSpec::new(vec![Field::string("page_id").range(1, 64).required()])),
                OpDef::write(
                    "create_page",
                    "Create a page in a database",
                    ParamSpec::new(vec![
                        Field::string("parent_database_id").range(1, 64).required(),
                        Field::object("properties").required(),
                        Field::array("children", Item::Object).max(100).default(json!([])),
                    ]),
                ),
                OpDef::write(
                    "append_blocks",
                    "Append child blocks to a page or block",
                    ParamSpec::new(vec![Field::string("block_id").range(1, 64).required(), Field::array("children", Item::Object).range(1, 100).required()]),
                ),
            ],
        }
    }
}

#[async_trait]
impl Connector for NotionConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.notion"
    }
    fn title(&self) -> &str {
        "Notion"
    }
    fn description(&self) -> &str {
        "Notion API with an internal integration token."
    }
    fn credential_type(&self) -> &str {
        "notion_token"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn default_base_url(&self) -> Option<&str> {
        Some("https://api.notion.com/v1")
    }
    fn rest(&self) -> RestSpec {
        RestSpec::bearer(self.default_base_url()).header("Notion-Version", "2022-06-28")
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let spec = self.rest();
        match op.name {
            "query_database" => {
                let mut results: Vec<Value> = Vec::new();
                let mut cursor = pick_cursor(p.str("cursor"), p.str("start_cursor"), "start_cursor")?;
                for _ in 0..call.max_pages() {
                    let mut body = json!({"page_size": p.int_or("page_size", 50).clamp(1, 100)});
                    if let Some(f) = p.obj("filter").filter(|f| !f.is_empty()) {
                        body["filter"] = Value::Object(f.clone());
                    }
                    if let Some(c) = &cursor {
                        body["start_cursor"] = json!(c);
                    }
                    let path = format!("/databases/{}/query", safe_id(p.req_str("database_id")?, "identifier")?);
                    let data = api(call, &spec, ApiReq::new(Method::Post, path).json(body)).await?.json()?;
                    if let Some(a) = data.get("results").and_then(Value::as_array) {
                        results.extend(a.iter().cloned());
                    }
                    cursor = if data.get("has_more") == Some(&json!(true)) { data.get("next_cursor").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string) } else { None };
                    if cursor.is_none() {
                        break;
                    }
                }
                let truncated = cursor.is_some();
                Ok(result_data(json!(results), cursor, truncated))
            }
            "get_page" => {
                let r = api(call, &spec, ApiReq::get(format!("/pages/{}", safe_id(p.req_str("page_id")?, "identifier")?))).await?;
                Ok(result_data(r.json()?, None, false))
            }
            "create_page" => {
                let body = json!({
                    "parent": {"database_id": p.req_str("parent_database_id")?},
                    "properties": p.get("properties"),
                    "children": p.get("children").cloned().unwrap_or_else(|| json!([])),
                });
                let d = api(call, &spec, ApiReq::post_write("/pages").json(body)).await?.json()?;
                Ok(result_data(json!({"id": d.get("id"), "url": d.get("url")}), None, false))
            }
            _ => {
                let path = format!("/blocks/{}/children", safe_id(p.req_str("block_id")?, "identifier")?);
                let r = api(call, &spec, ApiReq::new(Method::Patch, path).write().json(json!({"children": p.get("children")}))).await?.json()?;
                let n = r.get("results").and_then(Value::as_array).map_or(0, Vec::len);
                Ok(result_data(json!({"count": n}), None, false))
            }
        }
    }
}
