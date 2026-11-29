//! Outbound webhooks: generic JSON webhook, Discord and Microsoft Teams incoming webhooks.
//!
//! The webhook URL is itself a secret, so Discord/Teams hold it in the secrets store
//! (`credential_ref`); the generic webhook may instead take a non-secret `url` param. Every URL
//! passes the outbound SSRF policy, is POSTed once (never retried) and the origin is pinned.
//! Docs: <https://discord.com/developers/docs/resources/webhook#execute-webhook>,
//! <https://learn.microsoft.com/en-us/microsoftteams/platform/webhooks-and-connectors/how-to/connectors-using>.
//! The Python source has no HMAC-signed webhook variant; none is implemented.

use async_trait::async_trait;
use serde_json::{json, Value};
use url::Url;

use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, Result};
use crate::http::{check_request_size, result_data, Req, MAX_REQUEST_BYTES};
use crate::params::{Field, ParamSpec, Params};
use nexura_core::http::Method;

const FORBIDDEN_HEADERS: &[&str] = &["authorization", "cookie", "host", "content-length", "proxy-authorization"];

fn check_host(call: &Call, url: &str, suffixes: &[&str]) -> Result<()> {
    if suffixes.is_empty() {
        return Ok(());
    }
    let host = Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default();
    let allowed = call.http.allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host));
    if allowed || suffixes.iter().any(|s| host == *s || host.ends_with(&format!(".{s}"))) {
        return Ok(());
    }
    Err(ConnectorError::invalid_params("webhook host is not a recognised vendor host"))
}

async fn post(call: &mut Call, url: String, headers: Vec<(String, String)>, body: Value) -> Result<Value> {
    call.http.base_origin = Some(url.clone());
    let mut req = Req::new(Method::Post, url).json(body).write();
    req.headers.push(("Content-Type".into(), "application/json".into()));
    req.headers.extend(headers);
    let r = call.http.request(req).await?;
    Ok(result_data(json!({"status_code": r.status}), None, false))
}

/// Generic JSON webhook.
pub struct WebhookConnector {
    ops: Vec<OpDef>,
}

impl Default for WebhookConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl WebhookConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![OpDef::write(
                "send",
                "POST a JSON payload to a webhook URL",
                ParamSpec::new(vec![
                    Field::object("payload").required(),
                    Field::string("url").max(2048),
                    Field::object("headers").default(json!({})),
                    Field::string("idempotency_key").max(128),
                ]),
            )],
        }
    }
}

#[async_trait]
impl Connector for WebhookConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.webhook"
    }
    fn title(&self) -> &str {
        "Webhook (outbound)"
    }
    fn description(&self) -> &str {
        "POST JSON to a webhook URL. The URL is the credential (credential_ref) or a non-secret 'url' param; both pass the SSRF policy."
    }
    fn credential_type(&self) -> &str {
        "webhook_url"
    }
    fn needs_credential(&self) -> bool {
        false
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }

    async fn run(&self, _op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let url = match p.str("url").filter(|u| !u.is_empty()) {
            Some(u) => u.to_string(),
            None if !call.secret.is_empty() => call.secret.clone(),
            None => return Err(ConnectorError::missing_credential("provide config 'credential_ref' or a 'url' param")),
        };
        let payload = p.get("payload").cloned().unwrap_or(Value::Null);
        check_request_size(&payload, "webhook payload", MAX_REQUEST_BYTES)?;
        let mut headers: Vec<(String, String)> = Vec::new();
        for (k, v) in p.obj("headers").into_iter().flatten() {
            let v = v.as_str().ok_or_else(|| ConnectorError::invalid_params(format!("invalid params (headers.{k}: Input should be a valid string)")))?;
            if !FORBIDDEN_HEADERS.contains(&k.to_ascii_lowercase().as_str()) {
                headers.push((k.clone(), v.to_string()));
            }
        }
        if let Some(key) = p.str("idempotency_key") {
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("idempotency-key"));
            headers.push(("Idempotency-Key".into(), key.to_string()));
        }
        post(call, url, headers, payload).await
    }
}

/// Discord webhook (`discord.com` / `discordapp.com` hosts unless allow-listed).
pub struct DiscordConnector {
    ops: Vec<OpDef>,
}

impl Default for DiscordConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![OpDef::write(
                "send_message",
                "Send a message through a Discord webhook",
                ParamSpec::new(vec![Field::string("content").range(1, 2000).required(), Field::string("username").max(80)]),
            )],
        }
    }
}

#[async_trait]
impl Connector for DiscordConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.discord"
    }
    fn title(&self) -> &str {
        "Discord (webhook)"
    }
    fn description(&self) -> &str {
        "Discord webhook; the webhook URL is held in the secrets store."
    }
    fn credential_type(&self) -> &str {
        "discord_webhook_url"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    async fn run(&self, _op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let url = call.secret.clone();
        check_host(call, &url, &["discord.com", "discordapp.com"])?;
        let mut body = json!({"content": p.req_str("content")?, "allowed_mentions": {"parse": []}});
        if let Some(u) = p.str("username") {
            body["username"] = json!(u);
        }
        post(call, url, vec![], body).await
    }
}

/// Microsoft Teams incoming webhook.
pub struct TeamsConnector {
    ops: Vec<OpDef>,
}

impl Default for TeamsConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamsConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![OpDef::write(
                "send_message",
                "Send a message through a Teams incoming webhook",
                ParamSpec::new(vec![Field::string("text").range(1, 20000).required(), Field::string("title").max(256)]),
            )],
        }
    }
}

#[async_trait]
impl Connector for TeamsConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.teams"
    }
    fn title(&self) -> &str {
        "Microsoft Teams (incoming webhook)"
    }
    fn description(&self) -> &str {
        "Teams incoming webhook; the URL is held in the secrets store."
    }
    fn credential_type(&self) -> &str {
        "teams_webhook_url"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    async fn run(&self, _op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let url = call.secret.clone();
        check_host(call, &url, &["webhook.office.com", "logic.azure.com", "office.com"])?;
        let mut card = json!({"@type": "MessageCard", "@context": "https://schema.org/extensions", "text": p.req_str("text")?});
        if let Some(t) = p.str("title") {
            card["title"] = json!(t);
        }
        post(call, url, vec![], card).await
    }
}
