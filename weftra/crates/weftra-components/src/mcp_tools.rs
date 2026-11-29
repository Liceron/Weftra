//! `MCPTools`: the tools of an MCP server (stdio, legacy SSE or Streamable HTTP) exposed as agent tools, and the
//! `response` output that calls one selected tool from the canvas.
//!
//! `mcp_server` follows Langflow's `McpInput`: the value is a server name (resolved through the host's
//! [`McpServerResolver`](crate::McpServerResolver) for the run's user), Langflow's `{name, config}` object, or (kept
//! from the first version of this component) a bare `http(s)` URL. Stdio servers run local commands, so they are
//! only started for configurations the host vetted (resolver) or when the host switched
//! [`McpToolsComponent::allow_inline_stdio`] on; the command must also be on the stdio allow-list (see
//! [`McpToolsComponent::with_stdio_commands`]).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, SseDecoder};
use nexura_core::DynTool;
use weftra_core::value::Table;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_mcp::{CallOptions, ClientConfig, ContentBlock, HttpClientConfig, Inbound, McpClient, McpError, McpResult, McpToolset, McpTransport, StdioConfig, StdioTransport, StreamableHttpTransport, ToolDefinition, ToolsetConfig, TransportKind};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use url::Url;

use crate::options::{BuiltinOptions, McpServerConfig};
use crate::util::*;

// ---------------------------------------------------------------------------------------------
// Legacy SSE client transport (`GET` event stream + `POST` endpoint)
// ---------------------------------------------------------------------------------------------

/// MCP over the legacy HTTP+SSE transport (protocol 2024-11-05): the server announces the message endpoint in an
/// `endpoint` event, requests are `POST`ed there and replies arrive as `message` events on the stream.
pub struct SseClientTransport {
    http: DynTransport,
    post_url: String,
    headers: Vec<(String, String)>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Inbound>>,
    task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SseClientTransport {
    /// Open the event stream at `url` and wait for the endpoint announcement.
    pub async fn connect(http: DynTransport, url: &str, headers: Vec<(String, String)>) -> McpResult<Self> {
        let base = Url::parse(url).map_err(|_| McpError::Config("Invalid MCP SSE URL".into()))?;
        let mut req = HttpRequest::get(url).header("Accept", "text/event-stream").header("Cache-Control", "no-cache").timeout(Some(Duration::from_secs(3600)));
        for (k, v) in &headers {
            req = req.header(k.clone(), v.clone());
        }
        let resp = http.send(req).await.map_err(|e| McpError::Transport(e.to_string()))?;
        if !resp.is_success() {
            return Err(McpError::Transport(format!("MCP SSE connection failed (HTTP {})", resp.status)));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let (ep_tx, ep_rx) = tokio::sync::oneshot::channel::<String>();
        let mut body = resp.body;
        let task = tokio::spawn(async move {
            let mut dec = SseDecoder::new();
            let mut ep_tx = Some(ep_tx);
            let mut emit = |ev: nexura_core::http::SseEvent| {
                match ev.event.as_deref() {
                    Some("endpoint") => {
                        if let Some(t) = ep_tx.take() {
                            let _ = t.send(ev.data.trim().to_owned());
                        }
                    }
                    None | Some("message") => {
                        let item = match serde_json::from_str::<Value>(&ev.data) {
                            Ok(v) => Inbound::Message(v),
                            Err(_) => Inbound::Malformed(ev.data.chars().take(80).collect()),
                        };
                        let _ = tx.send(item);
                    }
                    _ => {}
                }
            };
            while let Some(chunk) = body.next().await {
                let Ok(chunk) = chunk else { break };
                for ev in dec.feed(&chunk) {
                    emit(ev);
                }
            }
            if let Some(ev) = dec.finish() {
                emit(ev);
            }
        });
        let endpoint = match tokio::time::timeout(Duration::from_secs(10), ep_rx).await {
            Ok(Ok(e)) => e,
            _ => {
                task.abort();
                return Err(McpError::Transport("MCP SSE server did not announce a message endpoint".into()));
            }
        };
        let post = base.join(&endpoint).map_err(|_| McpError::Transport("MCP SSE endpoint is not a valid URL".into()))?;
        if post.origin() != base.origin() {
            task.abort();
            return Err(McpError::Transport("MCP SSE endpoint points to a different origin".into()));
        }
        Ok(Self { http, post_url: post.to_string(), headers, rx: tokio::sync::Mutex::new(rx), task: parking_lot::Mutex::new(Some(task)) })
    }
}

#[async_trait]
impl McpTransport for SseClientTransport {
    async fn send(&self, message: Value) -> McpResult<()> {
        let mut req = HttpRequest::post(self.post_url.clone()).header("Content-Type", "application/json").json(&message).timeout(Some(Duration::from_secs(60)));
        for (k, v) in &self.headers {
            req = req.header(k.clone(), v.clone());
        }
        let resp = self.http.send(req).await.map_err(|e| McpError::Transport(e.to_string()))?;
        if !resp.is_success() {
            return Err(McpError::Transport(format!("MCP SSE message POST failed (HTTP {})", resp.status)));
        }
        Ok(())
    }
    async fn recv(&self) -> McpResult<Option<Inbound>> {
        Ok(self.rx.lock().await.recv().await)
    }
    async fn close(&self) -> McpResult<()> {
        if let Some(t) = self.task.lock().take() {
            t.abort();
        }
        Ok(())
    }
    fn kind(&self) -> TransportKind {
        TransportKind::Stream
    }
}

/// The transport for server connections: the injected one, else (private hosts blocked) the destination-pinned
/// transport, so a hostname resolving to a private or metadata address is refused.
fn outbound(opts: &BuiltinOptions) -> DynTransport {
    #[cfg(feature = "integrations")]
    if opts.transport.is_none() && opts.network.block_private_hosts {
        return Arc::new(nexura_tools::PinnedTransport::system(nexura_tools::DestinationPolicy::default()));
    }
    opts.transport_or_default()
}

fn scrub(msg: &str, secrets: &[&str]) -> String {
    safe_error_snippet(msg, secrets)
}

/// The outbound destination rule for user-supplied server URLs: `http(s)` only, no loopback / private /
/// link-local / metadata hosts unless the host configured the options to allow them.
fn check_user_url(opts: &BuiltinOptions, raw: &str) -> Result<Url, ComponentError> {
    let u = Url::parse(raw.trim()).map_err(|_| ComponentError::build("Invalid MCP server URL"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(ComponentError::build(format!("Unsupported URL scheme '{}'", u.scheme())));
    }
    let host = u.host_str().ok_or_else(|| ComponentError::build("MCP server URL has no host"))?.trim_matches(['[', ']']).to_ascii_lowercase();
    let private = host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") || {
        use std::net::IpAddr;
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(a)) => a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified() || a.is_broadcast() || a.octets()[0] == 100 && (a.octets()[1] & 0xc0) == 64,
            Ok(IpAddr::V6(a)) => {
                let embedded = a.to_ipv4_mapped();
                a.is_loopback() || a.is_unspecified() || (a.segments()[0] & 0xfe00) == 0xfc00 || (a.segments()[0] & 0xffc0) == 0xfe80 || embedded.is_some_and(|v| v.is_loopback() || v.is_private() || v.is_link_local())
            }
            Err(_) => false,
        }
    };
    if opts.network.block_private_hosts && private {
        return Err(ComponentError::build(format!("Requests to private or local host '{host}' are blocked")));
    }
    Ok(u)
}

// ---------------------------------------------------------------------------------------------
// Server resolution and connection
// ---------------------------------------------------------------------------------------------

/// HTTP flavour of a remote server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpMode {
    /// Streamable HTTP first, legacy SSE when that fails.
    Auto,
    /// Streamable HTTP only.
    Streamable,
    /// Legacy SSE only.
    Sse,
}

/// Where and how to reach a server.
#[derive(Debug, Clone)]
pub(crate) enum Target {
    /// A local child process.
    Stdio(McpServerConfig),
    /// A remote endpoint.
    Http { url: String, headers: Vec<(String, String)>, mode: HttpMode },
}

fn mode_of(s: &str) -> HttpMode {
    let l = s.to_ascii_lowercase();
    if l.contains("sse") && !l.contains("stream") {
        HttpMode::Sse
    } else if l.contains("stream") {
        HttpMode::Streamable
    } else {
        HttpMode::Auto
    }
}

fn str_map(v: Option<&Value>) -> Vec<(String, String)> {
    match v {
        Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), json_to_string(v))).collect(),
        Some(Value::Array(a)) => a.iter().filter_map(|x| Some((json_to_string(x.get("key")?), json_to_string(x.get("value")?)))).collect(),
        _ => vec![],
    }
}

/// A server configuration object as stored by Langflow (`{command, args, env}` or `{url, headers, mode}`) or by this
/// crate (`transport`).
fn target_from_config(c: &Value) -> Result<Target, ComponentError> {
    if let Some(cmd) = c.get("command").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        let cfg = McpServerConfig {
            name: json_to_string(c.get("name").unwrap_or(&Value::Null)),
            transport: "stdio".into(),
            url: None,
            command: Some(cmd.to_owned()),
            args: c.get("args").and_then(Value::as_array).map(|a| a.iter().map(json_to_string).collect()).unwrap_or_default(),
            env: str_map(c.get("env")).into_iter().collect(),
            headers: Default::default(),
        };
        return Ok(Target::Stdio(cfg));
    }
    let url = c.get("url").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or_else(|| ComponentError::build("MCP server configuration needs a 'command' or a 'url'"))?;
    let mode = c.get("mode").or_else(|| c.get("transport")).and_then(Value::as_str).map(mode_of).unwrap_or(HttpMode::Auto);
    Ok(Target::Http { url: url.to_owned(), headers: str_map(c.get("headers")), mode })
}

fn target_from_resolved(c: McpServerConfig) -> Result<Target, ComponentError> {
    if c.transport.eq_ignore_ascii_case("stdio") || c.command.is_some() && c.url.is_none() {
        return Ok(Target::Stdio(c));
    }
    let url = c.url.clone().ok_or_else(|| ComponentError::build(format!("MCP server '{}' has no URL", c.name)))?;
    Ok(Target::Http { url, headers: c.headers.into_iter().collect(), mode: mode_of(&c.transport) })
}

/// The `mcp_server` input as `(name or url, inline config)`.
fn server_value(ctx: &ComponentContext) -> Result<(String, Option<Value>), ComponentError> {
    let v = match ctx.input("mcp_server") {
        None | Some(FlowValue::Null) => return Err(ComponentError::build("MCP Server is required")),
        Some(FlowValue::Json(v)) => v.clone(),
        Some(FlowValue::Data(d)) => Value::Object(d.data.clone()),
        Some(other) => {
            let s = other.to_text().map_err(err)?.trim().to_owned();
            if s.starts_with('{') {
                serde_json::from_str(&s).map_err(|_| ComponentError::build("MCP server must be a name or an object with a name and optional config."))?
            } else {
                Value::String(s)
            }
        }
    };
    match v {
        Value::String(s) if s.trim().is_empty() => Err(ComponentError::build("MCP Server is required")),
        Value::String(s) => Ok((s, None)),
        Value::Object(m) => {
            let name = m.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
            let cfg = m.get("config").cloned().filter(Value::is_object);
            if name.is_empty() && cfg.is_none() {
                return Err(ComponentError::build("MCP Server is required"));
            }
            Ok((name, cfg))
        }
        _ => Err(ComponentError::build("MCP server must be a name or an object with a name and optional config.")),
    }
}

/// Component-level headers: an object or a list of `{key, value}` rows.
fn component_headers(ctx: &ComponentContext) -> Result<Vec<(String, String)>, ComponentError> {
    const BAD_HEADERS: &str = "Headers must be an object or a list of {key, value} objects";
    let v = match ctx.input("headers").map(FlowValue::to_json_value) {
        None => return Ok(vec![]),
        Some(Value::String(s)) if s.trim().is_empty() => return Ok(vec![]),
        Some(Value::String(s)) => serde_json::from_str::<Value>(&s).map_err(|_| ComponentError::build(BAD_HEADERS))?,
        Some(other) => other,
    };
    match &v {
        Value::Null => Ok(vec![]),
        Value::Object(_) => Ok(str_map(Some(&v))),
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                let key = item.get("key").and_then(Value::as_str).ok_or_else(|| ComponentError::build("each header needs a 'key'"))?;
                out.push((key.to_owned(), item.get("value").map(json_to_string).unwrap_or_default()));
            }
            Ok(out)
        }
        _ => Err(ComponentError::build(BAD_HEADERS)),
    }
}

/// How stdio servers are allowed to start.
#[derive(Debug, Clone, Default)]
pub(crate) struct StdioPolicy {
    /// Allow stdio for a configuration that only exists in the flow JSON (no resolver vouched for it).
    pub inline: bool,
    /// Replace the default launcher allow-list (`None`: nexura-mcp's default).
    pub commands: Option<Vec<String>>,
    /// Any command (tests, trusted deployments).
    pub any_command: bool,
}

/// Resolve the `mcp_server` input (+ headers, api key) into a connection target. Returns the target and the
/// credentials to scrub from error messages.
pub(crate) async fn resolve_target(opts: &BuiltinOptions, ctx: &ComponentContext, policy: &StdioPolicy) -> Result<(Target, Vec<String>), ComponentError> {
    let (name, inline) = server_value(ctx)?;
    let mut secrets: Vec<String> = Vec::new();
    let mut vetted = false;
    let mut target = if name.starts_with("http://") || name.starts_with("https://") {
        Target::Http { url: name.clone(), headers: vec![], mode: HttpMode::Auto }
    } else {
        let resolved = match &opts.mcp_servers {
            Some(r) if !name.is_empty() => r.resolve(ctx.user_id(), &name).await.ok(),
            _ => None,
        };
        match (resolved, inline) {
            (Some(cfg), _) => {
                vetted = true;
                target_from_resolved(cfg)?
            }
            (None, Some(cfg)) => target_from_config(&cfg)?,
            (None, None) => return Err(ComponentError::build(format!("MCP server '{name}' is not configured. Add a server with this name in the MCP server settings before running this flow."))),
        }
    };
    match &mut target {
        Target::Http { url, headers, .. } => {
            check_user_url(opts, url)?;
            headers.extend(component_headers(ctx)?);
            if let Some(k) = secret_opt(ctx, "api_key") {
                if !headers.iter().any(|(h, _)| h.eq_ignore_ascii_case("authorization")) {
                    headers.push(("Authorization".into(), format!("Bearer {k}")));
                }
                secrets.push(k);
            }
            secrets.extend(headers.iter().map(|(_, v)| v.clone()).filter(|v| v.len() > 3));
        }
        Target::Stdio(cfg) => {
            if !(vetted || policy.inline) {
                return Err(ComponentError::build("stdio MCP servers can only be used when the server is configured by the operator (stdio is disabled for flow-embedded server configurations)"));
            }
            secrets.extend(cfg.env.values().filter(|v| v.len() > 3).cloned());
        }
    }
    Ok((target, secrets))
}

fn mcp_err(e: McpError, secrets: &[String]) -> ComponentError {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    ComponentError::build(scrub(&e.to_string(), &refs))
}

/// Connect to a target and negotiate the protocol.
pub(crate) async fn connect_target(opts: &BuiltinOptions, target: &Target, policy: &StdioPolicy, secrets: &[String]) -> Result<McpClient, ComponentError> {
    let http = outbound(opts);
    match target {
        Target::Stdio(cfg) => {
            let command = cfg.command.clone().ok_or_else(|| ComponentError::build("stdio MCP server has no command"))?;
            let mut sc = StdioConfig::new(command).args(cfg.args.clone());
            for (k, v) in &cfg.env {
                sc = sc.env(k.clone(), v.clone());
            }
            if policy.any_command {
                sc = sc.allow_any_command();
            } else if let Some(cmds) = &policy.commands {
                sc = sc.allow_commands(cmds.clone());
            }
            let transport = Arc::new(StdioTransport::spawn(&sc).map_err(|e| mcp_err(e, secrets))?);
            McpClient::connect(transport, ClientConfig::default()).await.map_err(|e| mcp_err(e, secrets))
        }
        Target::Http { url, headers, mode } => {
            let streamable = || async {
                let mut cfg = HttpClientConfig::new(url.clone());
                for (k, v) in headers {
                    cfg = cfg.header(k.clone(), v.clone());
                }
                let t: Arc<dyn McpTransport> = Arc::new(StreamableHttpTransport::new(http.clone(), cfg));
                McpClient::connect(t, ClientConfig::default()).await
            };
            let sse = || async {
                let t: Arc<dyn McpTransport> = Arc::new(SseClientTransport::connect(http.clone(), url, headers.clone()).await?);
                McpClient::connect(t, ClientConfig::default()).await
            };
            match mode {
                HttpMode::Streamable => streamable().await.map_err(|e| mcp_err(e, secrets)),
                HttpMode::Sse => sse().await.map_err(|e| mcp_err(e, secrets)),
                HttpMode::Auto => match streamable().await {
                    Ok(c) => Ok(c),
                    Err(first) => match sse().await {
                        Ok(c) => Ok(c),
                        Err(second) => Err(ComponentError::build(format!("{}; SSE fallback: {}", mcp_err(first, secrets), mcp_err(second, secrets)))),
                    },
                },
            }
        }
    }
}

fn timeout_of(ctx: &ComponentContext) -> Result<Option<Duration>, ComponentError> {
    match float_opt(ctx, "tool_execution_timeout")? {
        Some(t) if t < 0.0 => Err(ComponentError::build("Tool Execution Timeout must be greater than or equal to 0.")),
        Some(t) if t.is_finite() && t > 0.0 => Ok(Some(Duration::from_secs_f64(t))),
        _ => Ok(None),
    }
}

/// Coerce an input value to the JSON type the tool schema declares.
fn coerce(v: &FlowValue, ty: Option<&str>) -> Value {
    match (ty, v) {
        (Some("integer"), v) => v.to_text().ok().and_then(|s| s.trim().parse::<i64>().ok()).map(Value::from).unwrap_or_else(|| v.to_json_value()),
        (Some("number"), v) => v.to_text().ok().and_then(|s| s.trim().parse::<f64>().ok()).map(Value::from).unwrap_or_else(|| v.to_json_value()),
        (Some("boolean"), v) => v.to_bool().map(Value::Bool).unwrap_or_else(|_| v.to_json_value()),
        (Some("object" | "array"), FlowValue::Text(s)) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone())),
        (_, FlowValue::Text(s)) => Value::String(s.clone()),
        (_, v) => v.to_json_value(),
    }
}

/// Arguments for a tool call from the vertex inputs named after the tool's schema properties (flattened nested
/// properties use `a.b` keys, as Langflow's schema inputs do).
fn tool_arguments(def: &ToolDefinition, ctx: &ComponentContext) -> Value {
    let mut out = Map::new();
    let props = def.input_schema.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
    for (name, schema) in &props {
        if let Some(v) = ctx.input(name) {
            if matches!(v, FlowValue::Null) || matches!(v, FlowValue::Text(s) if s.is_empty()) {
                continue;
            }
            out.insert(name.clone(), coerce(v, schema.get("type").and_then(Value::as_str)));
        }
    }
    for (k, v) in ctx.inputs() {
        if let Some((head, tail)) = k.split_once('.') {
            if props.contains_key(head) && !matches!(v, FlowValue::Null) {
                let entry = out.entry(head.to_owned()).or_insert_with(|| json!({}));
                if let Value::Object(m) = entry {
                    m.insert(tail.to_owned(), v.to_json_value());
                }
            }
        }
    }
    Value::Object(out)
}

/// Rows of `response` (Langflow `process_output_item`): a text block holding a JSON object becomes that object.
fn response_rows(result: &nexura_mcp::CallToolResult) -> Vec<Map<String, Value>> {
    result
        .content
        .iter()
        .map(|b| {
            let item = serde_json::to_value(b).unwrap_or(Value::Null);
            let mut m = match item {
                Value::Object(m) => m,
                other => [("type".to_owned(), json!("text")), ("text".to_owned(), other)].into_iter().collect(),
            };
            m.retain(|_, v| !v.is_null());
            if let ContentBlock::Text { text, .. } = b {
                match serde_json::from_str::<Value>(text) {
                    Ok(Value::Object(p)) => return p,
                    Ok(other) => {
                        let mut r = Map::new();
                        r.insert("text".into(), json!(text));
                        r.insert("parsed_value".into(), other);
                        r.insert("type".into(), json!("text"));
                        return r;
                    }
                    Err(_) => {}
                }
            }
            m
        })
        .collect()
}

/// Rows of a preset's `response` (flatten JSON objects / arrays of objects, keep everything else).
pub(crate) fn preset_rows(result: &nexura_mcp::CallToolResult) -> Vec<Map<String, Value>> {
    let mut rows = Vec::new();
    for b in &result.content {
        let item = serde_json::to_value(b).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let ContentBlock::Text { text, .. } = b else {
            rows.push(item);
            continue;
        };
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(p)) => rows.push(p),
            Ok(Value::Array(a)) if !a.is_empty() && a.iter().all(Value::is_object) => rows.extend(a.into_iter().filter_map(|x| x.as_object().cloned())),
            Ok(other) => {
                let mut r = Map::new();
                r.insert("type".into(), json!("text"));
                r.insert("text".into(), json!(text));
                r.insert("parsed_value".into(), other);
                rows.push(r);
            }
            Err(_) => rows.push(item),
        }
    }
    rows
}

/// Call `tool` and map failures: a tool-side error becomes `MCP tool '<name>' failed: <text>`.
pub(crate) async fn call_selected(client: &McpClient, tool: &str, args: Value, timeout: Option<Duration>, ctx: &ComponentContext, secrets: &[String]) -> Result<nexura_mcp::CallToolResult, ComponentError> {
    let opts = CallOptions { timeout, cancel: Some(ctx.cancel_token()), ..CallOptions::default() };
    let result = client.call_tool_with(tool, args, opts).await.map_err(|e| mcp_err(e, secrets))?;
    if result.is_error {
        let text = result.text();
        let t = text.trim();
        return Err(ComponentError::build(format!("MCP tool '{tool}' failed: {}", if t.is_empty() { "no error detail provided" } else { t })));
    }
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// The component
// ---------------------------------------------------------------------------------------------

/// `MCPTools`: the server's tools as a `Tool` list for an agent, or one tool's result as a table (`response`).
pub struct McpToolsComponent {
    opts: BuiltinOptions,
    policy: StdioPolicy,
}

impl McpToolsComponent {
    /// Create the component. Stdio servers start only for operator-configured servers (host resolver).
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts, policy: StdioPolicy::default() }
    }

    /// Also start stdio servers whose configuration exists only in the flow JSON. Off by default: it lets a flow
    /// author run commands on the host.
    pub fn allow_inline_stdio(mut self) -> Self {
        self.policy.inline = true;
        self
    }

    /// Replace the stdio launcher allow-list (default: `python`, `python3`, `uv`, `uvx`, `node`, `npx`).
    pub fn with_stdio_commands<I: IntoIterator<Item = S>, S: Into<String>>(mut self, commands: I) -> Self {
        self.policy.commands = Some(commands.into_iter().map(Into::into).collect());
        self
    }

    /// Allow any stdio executable (tests and fully trusted deployments).
    pub fn allow_any_stdio_command(mut self) -> Self {
        self.policy.any_command = true;
        self
    }
}

#[async_trait]
impl Component for McpToolsComponent {
    fn template(&self) -> ComponentTemplate {
        let tool = InputSpec::new("tool", "Tool", InputKind::Dropdown { options: vec![], combobox: true, toggle: false }).value(json!("")).required().real_time_refresh().attr("refresh_button", json!(true)).info("Name of the tool to execute (the `response` output calls it).");
        let mut placeholder = InputSpec::message_text("tool_placeholder", "Tool Placeholder").value(json!("")).tool_mode().hidden().info("Placeholder for the tool");
        placeholder.advanced = false;
        ComponentTemplate::new("MCPTools", "MCP Tools", "models_and_agents")
            .icon("Mcp")
            .description("Connect to an MCP server to use its tools.")
            .input(InputSpec::new("mcp_server", "MCP Server", InputKind::Other { class: "McpInput".into(), wire_type: "mcp".into() }).real_time_refresh().info("Select the MCP Server that will be used by this component"))
            .input(InputSpec::bool("use_cache", "Use Cached Server").value(json!(false)).advanced().info("Enable caching of MCP Server and tools to improve performance. Disable to always fetch the current tool list."))
            .input(InputSpec::bool("verify_ssl", "Verify SSL Certificate").value(json!(true)).advanced().info("Enable SSL certificate verification for HTTPS connections. Disable only for development."))
            .input(InputSpec::dict("headers", "Headers").advanced().list().info("HTTP headers to include with MCP server requests. Useful for authentication and custom headers."))
            .input(InputSpec::float("tool_execution_timeout", "Tool Execution Timeout (seconds)").value(json!(0.0)).advanced().real_time_refresh().info("Maximum time to wait for tool execution before timing out. 0 keeps the client default."))
            .input(tool)
            .input(placeholder)
            .input(InputSpec::secret("api_key", "API Key").advanced().info("Sent as a Bearer token to HTTP servers."))
            .input(InputSpec::str("tool_prefix", "Tool Name Prefix").advanced().info("Prepended to every tool name of the `tools` output."))
            .output(OutputDef::new("response", "Response", &["DataFrame", "Table"]).method("build_output"))
            .output(OutputDef::new("tools", "Tools", &["Tool"]).method("build_tools").no_tool())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let (target, secrets) = resolve_target(&self.opts, ctx, &self.policy).await?;
        match output {
            "response" => {
                let Some(tool) = opt(ctx, "tool")? else { return Ok(FlowValue::Table(Table::from_rows(vec![[("error".to_owned(), json!("You must select a tool"))].into_iter().collect()]))) };
                let timeout = timeout_of(ctx)?;
                let client = connect_target(&self.opts, &target, &self.policy, &secrets).await?;
                let res = async {
                    let defs = client.list_tools().await.map_err(|e| mcp_err(e, &secrets))?;
                    let def = defs.iter().find(|d| d.name == tool).ok_or_else(|| ComponentError::build(format!("Tool '{tool}' not found in available tools: {}", defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", "))))?;
                    let args = tool_arguments(def, ctx);
                    call_selected(&client, &tool, args, timeout, ctx, &secrets).await
                }
                .await;
                let _ = client.close().await;
                let rows = response_rows(&res.map_err(|e| ComponentError::build(format!("Error in build_output: {e}")))?);
                ctx.set_status(json!(format!("{} rows", rows.len())));
                Ok(FlowValue::Table(Table::from_rows(rows)))
            }
            _ => {
                check_timeout(ctx)?;
                let client = connect_target(&self.opts, &target, &self.policy, &secrets).await?;
                let tools = toolset_tools(client, ctx).await.map_err(|e| mcp_err(e, &secrets))?;
                ctx.set_status(json!(format!("{} tools", tools.len())));
                Ok(FlowValue::Tools(tools))
            }
        }
    }
}

fn check_timeout(ctx: &ComponentContext) -> Result<(), ComponentError> {
    timeout_of(ctx).map(|_| ())
}

/// The agent tools of a connected server (prefix and call timeout from the vertex inputs).
async fn toolset_tools(client: McpClient, ctx: &ComponentContext) -> McpResult<Vec<DynTool>> {
    let mut cfg = ToolsetConfig { name: "mcp".into(), prefix: opt(ctx, "tool_prefix").ok().flatten(), ..ToolsetConfig::default() };
    cfg.call_timeout = timeout_of(ctx).ok().flatten();
    McpToolset::new(client, cfg).tools().await
}

/// Connect a preset's fixed endpoint and return its tools (Tool Mode) or call one tool (`response`).
pub(crate) async fn preset_tools(opts: &BuiltinOptions, target: &Target, ctx: &ComponentContext, secrets: &[String]) -> Result<Vec<DynTool>, ComponentError> {
    let client = connect_target(opts, target, &StdioPolicy::default(), secrets).await?;
    toolset_tools(client, ctx).await.map_err(|e| mcp_err(e, secrets))
}

/// Run one preset tool and return the table rows.
pub(crate) async fn preset_response(opts: &BuiltinOptions, target: &Target, ctx: &ComponentContext, secrets: &[String]) -> Result<FlowValue, ComponentError> {
    let tool = opt(ctx, "tool")?.ok_or_else(|| ComponentError::build("Select a tool to run, or turn on Tool Mode and connect the Toolset output to an Agent."))?;
    let args = match opt(ctx, "tool_arguments")? {
        None => json!({}),
        Some(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            Ok(_) => return Err(ComponentError::build("Tool Arguments must be a JSON object (for example {\"topic\": \"orders\"}).")),
            Err(e) => return Err(ComponentError::build(format!("Tool Arguments must be a JSON object: {e}"))),
        },
    };
    let timeout = timeout_of(ctx)?;
    let client = connect_target(opts, target, &StdioPolicy::default(), secrets).await?;
    let res = async {
        let defs = client.list_tools().await.map_err(|e| mcp_err(e, secrets))?;
        if !defs.iter().any(|d| d.name == tool) {
            let mut names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
            names.sort_unstable();
            return Err(ComponentError::build(format!("Tool '{tool}' is not available on this server. Available tools: {}.", if names.is_empty() { "none".to_owned() } else { names.join(", ") })));
        }
        call_selected(&client, &tool, args, timeout, ctx, secrets).await
    }
    .await;
    let _ = client.close().await;
    let rows = preset_rows(&res?);
    ctx.set_status(json!(format!("{} rows", rows.len())));
    Ok(FlowValue::Table(Table::from_rows(rows)))
}
