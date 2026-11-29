//! Jira Cloud REST v3 connector (`email:api_token` basic auth; `base_url` is required and must
//! be operator-allow-listed). Docs: <https://developer.atlassian.com/cloud/jira/platform/rest/v3/>.

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, Result};
use crate::http::result_data;
use crate::params::{Field, ParamSpec, Params};
use crate::rest::{api, ApiReq, RestSpec};

const KEY_RE: &str = r"^[A-Z][A-Z0-9_]{1,31}-[0-9]{1,9}$";

/// Jira connector.
pub struct JiraConnector {
    ops: Vec<OpDef>,
}

impl Default for JiraConnector {
    fn default() -> Self {
        Self::new()
    }
}

/// Atlassian Document Format: one paragraph with one text node.
pub fn adf(text: &str) -> Value {
    json!({"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]})
}

impl JiraConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![
                OpDef::read(
                    "search",
                    "Run a JQL search",
                    ParamSpec::new(vec![
                        Field::string("jql").range(1, 2000).required(),
                        Field::integer("max_results").range(1, 100).default(json!(50)),
                        Field::integer("start_at").min(0).default(json!(0)),
                        Field::string("cursor").pattern("^[0-9]{1,9}$"),
                    ]),
                ),
                OpDef::read("get_issue", "Fetch one issue", ParamSpec::new(vec![Field::string("key").pattern(KEY_RE).required()])),
                OpDef::write(
                    "create_issue",
                    "Create an issue",
                    ParamSpec::new(vec![
                        Field::string("project_key").pattern(r"^[A-Z][A-Z0-9_]{1,31}$").required(),
                        Field::string("summary").range(1, 255).required(),
                        Field::string("issue_type").range(1, 60).default(json!("Task")),
                        Field::string("description").max(20000).default(json!("")),
                    ]),
                ),
                OpDef::write(
                    "add_comment",
                    "Comment on an issue",
                    ParamSpec::new(vec![Field::string("key").pattern(KEY_RE).required(), Field::string("body").range(1, 20000).required()]),
                ),
            ],
        }
    }
}

#[async_trait]
impl Connector for JiraConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.jira"
    }
    fn title(&self) -> &str {
        "Jira"
    }
    fn description(&self) -> &str {
        "Jira Cloud REST v3. Credential is 'email:api_token'; config base_url (https://<site>.atlassian.net) is required and passes the SSRF policy."
    }
    fn credential_type(&self) -> &str {
        "jira_basic"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn rest(&self) -> RestSpec {
        RestSpec::bearer(None).basic()
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let spec = self.rest();
        match op.name {
            "search" => {
                let mut start_at = p.int_or("start_at", 0);
                if let Some(c) = p.str("cursor") {
                    let c: i64 = c.parse().unwrap_or(0);
                    if start_at != 0 && start_at != c {
                        return Err(ConnectorError::invalid_params("cursor and start_at disagree; pass only cursor"));
                    }
                    start_at = c;
                }
                let r = api(
                    call,
                    &spec,
                    ApiReq::get("/rest/api/3/search").query([("jql", p.req_str("jql")?.to_string()), ("maxResults", p.int_or("max_results", 50).to_string()), ("startAt", start_at.to_string())]),
                )
                .await?
                .json()?;
                let issues = r.get("issues").cloned().unwrap_or_else(|| json!([]));
                let n = issues.as_array().map_or(0, Vec::len) as i64;
                let end = start_at + n;
                let total = r.get("total").and_then(Value::as_i64).unwrap_or(end);
                let more = end < total;
                Ok(result_data(issues, more.then(|| end.to_string()), more))
            }
            "get_issue" => {
                let r = api(call, &spec, ApiReq::get(format!("/rest/api/3/issue/{}", p.req_str("key")?))).await?;
                Ok(result_data(r.json()?, None, false))
            }
            "create_issue" => {
                let mut fields = json!({
                    "project": {"key": p.req_str("project_key")?},
                    "summary": p.req_str("summary")?,
                    "issuetype": {"name": p.str("issue_type").unwrap_or("Task")},
                });
                if let Some(d) = p.str("description").filter(|d| !d.is_empty()) {
                    fields["description"] = adf(d);
                }
                let r = api(call, &spec, ApiReq::post_write("/rest/api/3/issue").json(json!({"fields": fields}))).await?.json()?;
                Ok(result_data(json!({"id": r.get("id"), "key": r.get("key")}), None, false))
            }
            _ => {
                let r = api(
                    call,
                    &spec,
                    ApiReq::post_write(format!("/rest/api/3/issue/{}/comment", p.req_str("key")?)).json(json!({"body": adf(p.req_str("body")?)})),
                )
                .await?
                .json()?;
                Ok(result_data(json!({"id": r.get("id")}), None, false))
            }
        }
    }
}
