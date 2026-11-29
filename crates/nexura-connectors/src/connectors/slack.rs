//! Slack Web API connector (bot token, or an OAuth auth record that is refreshed).
//!
//! Docs: <https://api.slack.com/methods/chat.postMessage>, `conversations.list`,
//! `conversations.history`. Slack answers HTTP 200 with `ok:false`; errors are mapped here.

use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, Result};
use crate::http::{result_data, RateProfile};
use crate::pagination::{page_items, partial, resume};
use crate::params::{Field, ParamSpec, Params};
use crate::rest::{api, ApiReq, RefreshSpec, RestSpec};

/// Slack connector.
pub struct SlackConnector {
    ops: Vec<OpDef>,
}

impl Default for SlackConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl SlackConnector {
    /// Build the connector.
    pub fn new() -> Self {
        let paging = |extra: Vec<Field>| {
            let mut f = extra;
            f.push(Field::integer("limit").range(1, 200).default(json!(50)));
            f.push(Field::string("cursor"));
            f.push(Field::integer("max_items").range(1, 10000));
            ParamSpec::new(f)
        };
        Self {
            ops: vec![
                OpDef::write(
                    "post_message",
                    "Post a message to a Slack channel",
                    ParamSpec::new(vec![
                        Field::string("channel").range(1, 64).required(),
                        Field::string("text").range(1, 4000).required(),
                        Field::string("thread_ts").max(32),
                        Field::string("client_msg_id").pattern(r"^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$"),
                    ]),
                ),
                OpDef::read("list_channels", "List Slack channels", paging(vec![])),
                OpDef::read("read_history", "Read recent messages of a Slack channel", paging(vec![Field::string("channel").range(1, 64).required()])),
            ],
        }
    }
}

fn check_ok(payload: &Value) -> Result<&Value> {
    let Value::Object(m) = payload else { return Err(ConnectorError::upstream("unexpected Slack response shape")) };
    if m.get("ok") == Some(&Value::Bool(true)) {
        return Ok(payload);
    }
    let Some(err) = m.get("error").and_then(Value::as_str) else {
        return Err(ConnectorError::upstream("Slack returned an invalid error; check scopes and parameters"));
    };
    match err {
        "invalid_auth" | "not_authed" | "token_revoked" | "account_inactive" | "token_expired" => {
            Err(ConnectorError::auth_failed(format!("Slack rejected the credential ({err})")))
        }
        "ratelimited" => Err(ConnectorError::rate_limited("Slack rate limit reached", None)),
        "channel_not_found" | "not_in_channel" | "missing_scope" | "is_archived" | "invalid_arguments" => {
            Err(ConnectorError::upstream(format!("Slack API error: {err}; check channel membership, scopes and parameters")))
        }
        _ => Err(ConnectorError::upstream("Slack API rejected the operation; check token scopes, channel and parameters")),
    }
}

impl SlackConnector {
    async fn paged(
        &self,
        call: &mut Call,
        path: &str,
        fixed: Vec<(String, String)>,
        key: &str,
        p: &Params,
    ) -> Result<Value> {
        let spec = self.rest();
        let max_items = p.int("max_items").map(|m| m as usize);
        let (mut cursor, mut offset, limit) = resume(p.str("cursor"), p.int_or("limit", 50), 200, None)?;
        let mut items: Vec<Value> = Vec::new();
        let mut seen: Vec<Option<String>> = Vec::new();
        for _ in 0..call.max_pages() {
            let current = cursor.clone();
            seen.push(current.clone());
            let mut query = fixed.clone();
            query.push(("limit".into(), limit.clamp(1, 200).to_string()));
            if let Some(c) = &cursor {
                query.push(("cursor".into(), c.clone()));
            }
            let data = api(call, &spec, ApiReq::get(path).query(query)).await?.json()?;
            let data = check_ok(&data)?.clone();
            let page = page_items(&data, Some(key), offset)?;
            let remaining = match max_items {
                None => page.len(),
                Some(m) => m.saturating_sub(items.len()),
            };
            let end = (offset + remaining).min(page.len());
            items.extend(page[offset..end].iter().cloned());
            if offset + remaining < page.len() {
                return Ok(result_data(json!(items), Some(partial(current.as_deref(), offset + remaining, limit, None)), true));
            }
            offset = 0;
            let meta = data.get("response_metadata").cloned().unwrap_or(Value::Null);
            let next = match &meta {
                Value::Null => None,
                Value::Object(m) => match m.get("next_cursor") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
                    Some(_) => return Err(ConnectorError::upstream("Slack next_cursor must be a string")),
                },
                _ => return Err(ConnectorError::upstream("Slack pagination metadata must be an object")),
            };
            cursor = next;
            if let Some(c) = &cursor {
                if seen.contains(&Some(c.clone())) {
                    let mut out = result_data(json!(items), Some(c.clone()), true);
                    out["pagination_loop"] = json!(true);
                    return Ok(out);
                }
            }
            if data.get("has_more") == Some(&json!(true)) && cursor.is_none() {
                return Ok(result_data(json!(items), None, true));
            }
            if cursor.is_none() || max_items.is_some_and(|m| items.len() >= m) {
                break;
            }
        }
        let truncated = cursor.is_some();
        Ok(result_data(json!(items), cursor, truncated))
    }
}

#[async_trait]
impl Connector for SlackConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.slack"
    }
    fn title(&self) -> &str {
        "Slack"
    }
    fn description(&self) -> &str {
        "Slack Web API with a bot token held in the secrets store."
    }
    fn credential_type(&self) -> &str {
        "slack_bot_token"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn default_base_url(&self) -> Option<&str> {
        Some("https://slack.com/api")
    }
    fn rate_profile(&self) -> Option<RateProfile> {
        Some(RateProfile::Slack)
    }
    fn indeterminate_status(&self) -> bool {
        true
    }
    fn rest(&self) -> RestSpec {
        RestSpec::bearer(self.default_base_url()).refreshing(RefreshSpec {
            family: "slack",
            token_url: "https://slack.com/api/oauth.v2.access",
            github_app: false,
            app_jwt_provider: None,
        })
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        match op.name {
            "post_message" => {
                let mut body = json!({"channel": p.req_str("channel")?, "text": p.req_str("text")?});
                if let Some(t) = p.str("thread_ts") {
                    body["thread_ts"] = json!(t);
                }
                if let Some(id) = p.str("client_msg_id") {
                    body["client_msg_id"] = json!(id);
                } else if let Some(key) = call.ctx.idempotency_key.clone() {
                    body["client_msg_id"] = json!(Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string());
                }
                let spec = self.rest();
                let resp = api(call, &spec, ApiReq::post_write("/chat.postMessage").json(body)).await?.json()?;
                let d = check_ok(&resp)?;
                Ok(result_data(json!({"channel": d.get("channel"), "ts": d.get("ts")}), None, false))
            }
            "list_channels" => self.paged(call, "/conversations.list", vec![], "channels", &p).await,
            _ => {
                let ch = p.req_str("channel")?.to_string();
                self.paged(call, "/conversations.history", vec![("channel".into(), ch)], "messages", &p).await
            }
        }
    }
}
