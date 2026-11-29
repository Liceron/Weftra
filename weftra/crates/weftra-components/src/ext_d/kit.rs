//! Shared plumbing of the slice (d) components: a table-driven [`Def`] component, HTTP helpers that keep
//! credentials out of errors, the outbound destination check for user-supplied URLs, and small value helpers.

use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use nexura_core::http::{safe_error_snippet, HttpRequest, HttpResponse, Method};
use nexura_core::{DynTool, FnTool, ToolOutput, ToolSpec};
use weftra_core::value::{Data, Table};
use weftra_core::wire::FrontendNode;
use weftra_core::{Component, ComponentContext, RefreshContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};
use url::Url;

use crate::options::BuiltinOptions;
use crate::util::*;

/// `Data` output types.
pub(crate) const DATA: &[&str] = &["Data", "JSON"];
/// `DataFrame` output types.
pub(crate) const FRAME: &[&str] = &["DataFrame", "Table"];
/// `Message` output types.
pub(crate) const MSG: &[&str] = &["Message"];
/// `Tool` output types.
pub(crate) const TOOL: &[&str] = &["Tool"];

/// Boxed future of a handler.
pub(crate) type Out<'a> = BoxFuture<'a, Result<FlowValue, ComponentError>>;
/// A component body: options, resolved inputs, output name.
pub(crate) type Handler = for<'a> fn(&'a BuiltinOptions, &'a ComponentContext, &'a str) -> Out<'a>;

/// Pin a handler future (fixes the output type for `?` inference).
pub(crate) fn typed<'a, F: Future<Output = Result<FlowValue, ComponentError>> + Send + 'a>(f: F) -> Out<'a> {
    Box::pin(f)
}

/// Declare a handler function: `handler!(name, |o, c, out| { ... Ok(value) });`.
macro_rules! handler {
    ($name:ident, |$o:ident, $c:ident, $out:ident| $body:block) => {
        #[allow(unused_variables)]
        fn $name<'a>($o: &'a $crate::options::BuiltinOptions, $c: &'a weftra_core::ComponentContext, $out: &'a str) -> $crate::ext_d::kit::Out<'a> {
            $crate::ext_d::kit::typed(async move $body)
        }
    };
}
pub(crate) use handler;

/// Template refresh hook (Langflow `update_build_config`): the options, the edited node, the changed field (empty for
/// a full refresh), its new value and the editing user.
pub(crate) type Refresh = for<'a> fn(&'a BuiltinOptions, &'a mut FrontendNode, &'a str, &'a Value, &'a RefreshContext) -> BoxFuture<'a, Result<(), ComponentError>>;

/// A component defined by its template and a handler.
pub(crate) struct Def {
    tpl: ComponentTemplate,
    opts: BuiltinOptions,
    run: Handler,
    refresh: Option<Refresh>,
}

impl Def {
    /// Bind a template to its handler.
    pub(crate) fn new(opts: &BuiltinOptions, tpl: ComponentTemplate, run: Handler) -> Self {
        Self { tpl, opts: opts.clone(), run, refresh: None }
    }

    /// Add a template refresh hook (show / hide fields, fill dropdown options).
    pub(crate) fn with_refresh(mut self, refresh: Refresh) -> Self {
        self.refresh = Some(refresh);
        self
    }
}

/// Show or hide template fields.
pub(crate) fn set_show(node: &mut FrontendNode, names: &[&str], show: bool) {
    for n in names {
        if let Some(f) = node.field_mut(n) {
            f.show = show.into();
        }
    }
}

/// Replace the options of a dropdown field.
pub(crate) fn set_options(node: &mut FrontendNode, name: &str, options: Vec<String>) {
    if let Some(f) = node.field_mut(name) {
        f.options = weftra_core::wire::Maybe::Value(json!(options));
    }
}

#[async_trait]
impl Component for Def {
    fn template(&self) -> ComponentTemplate {
        self.tpl.clone()
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        (self.run)(&self.opts, ctx, output).await
    }
    async fn update_build_config_for(&self, node: &mut FrontendNode, field: &str, value: &Value, rctx: &RefreshContext) -> Result<(), ComponentError> {
        match self.refresh {
            Some(r) => r(&self.opts, node, field, value, rctx).await,
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Template helpers
// ---------------------------------------------------------------------------------------------

/// A secret field whose default names the variable holding it.
pub(crate) fn secret_var(name: &str, display: &str, var: &str) -> InputSpec {
    InputSpec::secret(name, display).value(json!(var))
}

/// `TabInput`.
pub(crate) fn tab(name: &str, display: &str, options: &[&str], default: &str) -> InputSpec {
    InputSpec::new(name, display, InputKind::Tab { options: options.iter().map(|s| (*s).to_owned()).collect() }).value(json!(default))
}

/// `NestedDictInput`.
pub(crate) fn nested_dict(name: &str, display: &str) -> InputSpec {
    InputSpec::new(name, display, InputKind::NestedDict)
}

/// `MultiselectInput`.
pub(crate) fn multiselect(name: &str, display: &str, options: &[&str]) -> InputSpec {
    InputSpec::new(name, display, InputKind::Multiselect { options: options.iter().map(|s| (*s).to_owned()).collect() })
}

/// The OAuth / bot token field of a connection-backed action component (spec 10, 2.15).
pub(crate) fn connection(display: &str) -> InputSpec {
    InputSpec::secret("connection", display).required().info("Name of the variable holding the OAuth access token (Slack: bot or user token).")
}

/// A template with the common metadata.
pub(crate) fn tpl(name: &str, display: &str, category: &str, icon: &str, description: &str) -> ComponentTemplate {
    ComponentTemplate::new(name, display, category).icon(icon).description(description)
}

// ---------------------------------------------------------------------------------------------
// Value helpers
// ---------------------------------------------------------------------------------------------

/// A JSON object as a map (`Null` and scalars give an empty map).
pub(crate) fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// `Data` value from a JSON object.
pub(crate) fn data_val(v: Value) -> FlowValue {
    FlowValue::Data(Data::from_map(obj(v)))
}

/// `Data` list as a flow value.
pub(crate) fn data_list(items: Vec<Data>) -> FlowValue {
    FlowValue::List(items.into_iter().map(FlowValue::Data).collect())
}

/// Table from JSON row objects.
pub(crate) fn table_val(rows: Vec<Value>) -> FlowValue {
    FlowValue::Table(Table::from_rows(rows.into_iter().map(obj).collect()))
}

/// Text of a JSON value (strings raw, other values as JSON, `Null` empty).
pub(crate) fn jstr(v: &Value) -> String {
    json_to_string(v)
}

/// Field `k` of `v` as an owned string (empty when missing).
pub(crate) fn field(v: &Value, k: &str) -> String {
    v.get(k).map(jstr).unwrap_or_default()
}

/// Truncate to `n` characters.
pub(crate) fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Comma separated list input, trimmed, blanks dropped.
pub(crate) fn csv(ctx: &ComponentContext, name: &str) -> Result<Vec<String>, ComponentError> {
    Ok(opt(ctx, name)?.map(|s| s.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect()).unwrap_or_default())
}

/// Required text input.
pub(crate) fn need(ctx: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    opt(ctx, name)?.ok_or_else(|| ComponentError::build(format!("{label} is required")))
}

/// Required credential.
pub(crate) fn need_secret(ctx: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    secret_opt(ctx, name).ok_or_else(|| ComponentError::build(format!("{label} is required")))
}

/// A JSON input given as `Data`, a JSON value, or a JSON string; `None` when blank.
pub(crate) fn json_input(ctx: &ComponentContext, name: &str) -> Result<Option<Value>, ComponentError> {
    let bad = |e: serde_json::Error| ComponentError::build(format!("{name} is not valid JSON: {e}"));
    match ctx.input(name) {
        None | Some(FlowValue::Null) => Ok(None),
        Some(FlowValue::Data(d)) => Ok(Some(Value::Object(d.data.clone()))),
        Some(FlowValue::Text(s)) if s.trim().is_empty() => Ok(None),
        Some(FlowValue::Text(s)) => serde_json::from_str(s).map(Some).map_err(bad),
        Some(FlowValue::Message(m)) if m.text.trim().is_empty() => Ok(None),
        Some(FlowValue::Message(m)) => serde_json::from_str(&m.text).map(Some).map_err(bad),
        Some(v) => Ok(Some(v.to_json_value())),
    }
}

/// Key/value pairs from a `dict` / table-of-rows input (object, `{key, value}` rows or `Data`).
pub(crate) fn pairs_input(ctx: &ComponentContext, name: &str) -> Vec<(String, Value)> {
    let Some(v) = ctx.input(name) else { return vec![] };
    let j = match v {
        FlowValue::Text(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        other => other.to_json_value(),
    };
    pairs_from_json(&j)
}

/// Key/value pairs from an object or a list of objects / `{key, value}` rows.
pub(crate) fn pairs_from_json(j: &Value) -> Vec<(String, Value)> {
    match j {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        Value::Array(a) => a
            .iter()
            .flat_map(|x| match (x.get("key"), x.get("value")) {
                (Some(k), Some(v)) => vec![(jstr(k), v.clone())],
                _ => x.as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default(),
            })
            .collect(),
        _ => vec![],
    }
}

// ---------------------------------------------------------------------------------------------
// Outbound HTTP
// ---------------------------------------------------------------------------------------------

/// Whether `host` is a loopback, private, link-local or metadata destination (literal addresses and well-known
/// local names; resolution is the transport's job).
pub(crate) fn host_is_private(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local") || h.ends_with(".internal") {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(ip) => nexura_tools::classify_address(ip).is_some(),
        Err(_) => false,
    }
}

/// Parse a user-supplied URL and apply the outbound policy (`http(s)` only; private hosts blocked unless the
/// host configured otherwise). `default_scheme` is prepended to bare hosts.
pub(crate) fn check_user_url(opts: &BuiltinOptions, raw: &str, default_scheme: &str) -> Result<Url, ComponentError> {
    let raw = raw.trim();
    let full = if raw.contains("://") { raw.to_owned() } else { format!("{default_scheme}://{raw}") };
    let u = Url::parse(&full).map_err(|_| ComponentError::build("Invalid URL"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(ComponentError::build(format!("Unsupported URL scheme '{}'", u.scheme())));
    }
    let host = u.host_str().ok_or_else(|| ComponentError::build("URL has no host"))?;
    if opts.network.block_private_hosts && host_is_private(host) {
        return Err(ComponentError::build(format!("Requests to private or local host '{host}' are blocked")));
    }
    Ok(u)
}

/// The transport for outbound requests: an injected transport (tests, embedding hosts) as is; otherwise, with the
/// private-host block on, the destination-pinned transport of `nexura-tools` (resolves, checks every address against
/// the policy and connects to the checked address, so DNS rebinding and hostnames pointing at metadata or private
/// addresses are refused).
pub(crate) fn net(opts: &BuiltinOptions) -> nexura_core::http::DynTransport {
    match &opts.transport {
        Some(t) => t.clone(),
        None if opts.network.block_private_hosts => Arc::new(nexura_tools::PinnedTransport::system(nexura_tools::DestinationPolicy::default())),
        None => opts.transport_or_default(),
    }
}

/// Replace every credential in `msg` and cap its length.
pub(crate) fn scrub(msg: &str, secrets: &[&str]) -> String {
    safe_error_snippet(msg, secrets)
}

/// Send a request through the injected transport. Transport errors are scrubbed of `secrets`.
pub(crate) async fn send(opts: &BuiltinOptions, ctx: &ComponentContext, mut req: HttpRequest, secrets: &[&str]) -> Result<HttpResponse, ComponentError> {
    ctx.check_cancelled()?;
    if req.timeout.is_none() {
        req.timeout = Some(Duration::from_secs(90));
    }
    let transport = net(opts);
    tokio::select! {
        r = transport.send(req) => r.map_err(|e| ComponentError::build(scrub(&e.to_string(), secrets))),
        () = ctx.cancelled() => Err(ComponentError::Cancelled),
    }
}

/// Read a successful response as text; a non-2xx status becomes `"<vendor> request failed (HTTP n): snippet"`.
pub(crate) async fn read_text(resp: HttpResponse, vendor: &str, secrets: &[&str]) -> Result<String, ComponentError> {
    let status = resp.status;
    let ok = resp.is_success();
    let text = resp.text().await.map_err(|e| ComponentError::build(scrub(&e.to_string(), secrets)))?;
    if !ok {
        return Err(ComponentError::build(format!("{vendor} request failed (HTTP {status}): {}", scrub(&text, secrets))));
    }
    Ok(text)
}

/// Read a successful response as JSON (same error rule as [`read_text`]).
pub(crate) async fn read_json(resp: HttpResponse, vendor: &str, secrets: &[&str]) -> Result<Value, ComponentError> {
    let text = read_text(resp, vendor, secrets).await?;
    serde_json::from_str(&text).map_err(|_| ComponentError::build(format!("{vendor} returned a response that is not JSON")))
}

/// Send `req` and read JSON.
pub(crate) async fn json_call(opts: &BuiltinOptions, ctx: &ComponentContext, req: HttpRequest, vendor: &str, secrets: &[&str]) -> Result<Value, ComponentError> {
    let resp = send(opts, ctx, req, secrets).await?;
    read_json(resp, vendor, secrets).await
}

/// Send `req` and read text.
pub(crate) async fn text_call(opts: &BuiltinOptions, ctx: &ComponentContext, req: HttpRequest, vendor: &str, secrets: &[&str]) -> Result<String, ComponentError> {
    let resp = send(opts, ctx, req, secrets).await?;
    read_text(resp, vendor, secrets).await
}

/// Percent-encode like Python's `quote(s, safe)`.
pub(crate) fn quote(s: &str, safe: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) || safe.as_bytes().contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-encode one query component (Python's `quote_plus`: space becomes `+`).
pub(crate) fn enc(s: &str) -> String {
    quote(s, "").replace("%20", "+")
}

/// `base?k=v&k=v` with encoded values (`None` values skipped).
pub(crate) fn with_query(base: &str, params: &[(&str, Option<String>)]) -> String {
    let q: Vec<String> = params.iter().filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={}", enc(v)))).collect();
    if q.is_empty() {
        base.to_owned()
    } else {
        format!("{base}{}{}", if base.contains('?') { '&' } else { '?' }, q.join("&"))
    }
}

/// A JSON request with a body.
pub(crate) fn json_req(method: Method, url: impl Into<String>, body: &Value) -> HttpRequest {
    HttpRequest::new(method, url).json(body)
}

/// Pause between polls (immediate under test so polling loops need no wall clock).
pub(crate) async fn pause(ctx: &ComponentContext, d: Duration) -> Result<(), ComponentError> {
    ctx.check_cancelled()?;
    #[cfg(test)]
    {
        let _ = d;
        tokio::task::yield_now().await;
        Ok(())
    }
    #[cfg(not(test))]
    {
        tokio::select! {
            () = tokio::time::sleep(d) => Ok(()),
            () = ctx.cancelled() => Err(ComponentError::Cancelled),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Legacy `LCToolComponent` support: `api_run_model` + `api_build_tool`
// ---------------------------------------------------------------------------------------------

/// The `api_run_model` / `api_build_tool` outputs of a legacy tool component.
pub(crate) fn legacy_tool_outputs(t: ComponentTemplate) -> ComponentTemplate {
    t.output(OutputDef::new("api_run_model", "Data", DATA).method("run_model").no_tool()).output(OutputDef::new("api_build_tool", "Tool", TOOL).method("build_tool").no_tool())
}

/// Render a handler result as tool text.
pub(crate) fn data_list_text(v: &FlowValue) -> String {
    match v {
        FlowValue::List(l) => l
            .iter()
            .map(|x| match x.to_data() {
                Ok(d) if !d.get_text().is_empty() => d.get_text(),
                Ok(d) => Value::Object(d.data).to_string(),
                Err(_) => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => other.to_text().unwrap_or_default(),
    }
}

/// A flow value from a tool argument.
fn arg_value(v: &Value) -> FlowValue {
    match v {
        Value::String(s) => FlowValue::Text(s.clone()),
        other => FlowValue::Json(other.clone()),
    }
}

/// Build the tool of a legacy component: a call runs `run` with the tool arguments laid over the vertex inputs and
/// returns its output as the tool text.
///
/// `map` renames tool argument keys to input names (`("query", "input_value")`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn legacy_tool(opts: &BuiltinOptions, ctx: &ComponentContext, run: Handler, run_output: &'static str, name: &str, description: &str, params: Value, map: &'static [(&'static str, &'static str)]) -> DynTool {
    let opts = opts.clone();
    let base = ctx.inputs().clone();
    let user = ctx.user_id().map(str::to_owned);
    let spec = ToolSpec::new(name, description, params);
    Arc::new(FnTool::new(spec, move |args, _tc| {
        let (opts, base, user) = (opts.clone(), base.clone(), user.clone());
        async move {
            let mut inputs = base;
            if let Value::Object(m) = &args {
                for (k, v) in m {
                    let key = map.iter().find(|(a, _)| a == k).map(|(_, b)| (*b).to_owned()).unwrap_or_else(|| k.clone());
                    inputs.insert(key, arg_value(v));
                }
            }
            let mut c = ComponentContext::standalone("tool", inputs);
            if let Some(u) = user {
                c = c.with_user_id(u);
            }
            Ok(match run(&opts, &c, run_output).await {
                Ok(v) => ToolOutput::text(data_list_text(&v)),
                Err(e) => ToolOutput::error(e.to_string()),
            })
        }
    }))
}

/// JSON schema of an object with string properties (`(name, description)`), all required.
pub(crate) fn str_schema(props: &[(&str, &str)]) -> Value {
    let p: Map<String, Value> = props.iter().map(|(k, d)| ((*k).to_owned(), json!({"type": "string", "description": d}))).collect();
    json!({"type": "object", "properties": p, "required": props.iter().map(|(k, _)| *k).collect::<Vec<_>>()})
}
