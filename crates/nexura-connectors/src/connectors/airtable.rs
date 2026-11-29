//! Airtable REST connector (personal access token).
//! Docs: <https://airtable.com/developers/web/api/introduction>.

use async_trait::async_trait;
use nexura_core::http::Method;
use serde_json::{json, Value};

use crate::connector::{Call, Connector, OpDef};
use crate::error::Result;
use crate::http::{check_request_size, result_data, safe_id, MAX_REQUEST_BYTES};
use crate::pagination::pick_cursor;
use crate::params::{Field, Item, ParamSpec, Params};
use crate::rest::{api, ApiReq};

/// Airtable connector.
pub struct AirtableConnector {
    ops: Vec<OpDef>,
}

impl Default for AirtableConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn table_fields() -> Vec<Field> {
    vec![Field::string("base_id").range(1, 64).required(), Field::string("table").range(1, 64).required()]
}

fn with_table(mut extra: Vec<Field>) -> ParamSpec {
    let mut f = table_fields();
    f.append(&mut extra);
    ParamSpec::new(f)
}

impl AirtableConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![
                OpDef::read(
                    "list_records",
                    "List records with offset pagination",
                    with_table(vec![
                        Field::integer("page_size").range(1, 100).default(json!(100)),
                        Field::string("filter_by_formula").max(1000),
                        Field::string("offset"),
                        Field::string("cursor"),
                    ]),
                ),
                OpDef::read("get_record", "Fetch one record", with_table(vec![Field::string("record_id").range(1, 64).required()])),
                OpDef::write("create_records", "Create up to 10 records", with_table(vec![Field::array("records", Item::Object).range(1, 10).required()])),
                OpDef::write("update_records", "Patch up to 10 records by id", with_table(vec![Field::array("records", Item::Object).range(1, 10).required()])),
            ],
        }
    }

    fn path(p: &Params) -> Result<String> {
        Ok(format!("/{}/{}", safe_id(p.req_str("base_id")?, "base")?, safe_id(p.req_str("table")?, "table")?))
    }
}

#[async_trait]
impl Connector for AirtableConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.airtable"
    }
    fn title(&self) -> &str {
        "Airtable"
    }
    fn description(&self) -> &str {
        "Airtable REST API with a personal access token."
    }
    fn credential_type(&self) -> &str {
        "airtable_token"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn default_base_url(&self) -> Option<&str> {
        Some("https://api.airtable.com/v0")
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let spec = self.rest();
        match op.name {
            "list_records" => {
                let mut records: Vec<Value> = Vec::new();
                let mut offset = pick_cursor(p.str("cursor"), p.str("offset"), "offset")?;
                for _ in 0..call.max_pages() {
                    let mut q = vec![("pageSize".to_string(), p.int_or("page_size", 100).to_string())];
                    if let Some(f) = p.str("filter_by_formula").filter(|f| !f.is_empty()) {
                        q.push(("filterByFormula".into(), f.into()));
                    }
                    if let Some(o) = &offset {
                        q.push(("offset".into(), o.clone()));
                    }
                    let data = api(call, &spec, ApiReq::get(Self::path(&p)?).query(q)).await?.json()?;
                    if let Some(a) = data.get("records").and_then(Value::as_array) {
                        records.extend(a.iter().cloned());
                    }
                    offset = data.get("offset").and_then(Value::as_str).filter(|o| !o.is_empty()).map(str::to_string);
                    if offset.is_none() {
                        break;
                    }
                }
                let truncated = offset.is_some();
                Ok(result_data(json!(records), offset, truncated))
            }
            "get_record" => {
                let path = format!("{}/{}", Self::path(&p)?, safe_id(p.req_str("record_id")?, "record id")?);
                Ok(result_data(api(call, &spec, ApiReq::get(path)).await?.json()?, None, false))
            }
            name => {
                let records = p.get("records").cloned().unwrap_or_else(|| json!([]));
                check_request_size(&records, "airtable records", MAX_REQUEST_BYTES)?;
                let method = if name == "create_records" { Method::Post } else { Method::Patch };
                let r = api(call, &spec, ApiReq::new(method, Self::path(&p)?).write().json(json!({"records": records}))).await?.json()?;
                let ids: Vec<Value> = r.get("records").and_then(Value::as_array).map(|a| a.iter().map(|x| x.get("id").cloned().unwrap_or(Value::Null)).collect()).unwrap_or_default();
                Ok(result_data(json!(ids), None, false))
            }
        }
    }
}
