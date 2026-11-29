//! MCP presets over `MCPTools`: `ConfluentContextEngine` (Confluent Real-Time Context Engine) and `WatsonxDataMCP`
//! (IBM watsonx.data remote MCP server). A preset fixes the endpoint shape and auth scheme of a known vendor server;
//! the flow author fills in IDs and a credential. Both connect over Streamable HTTP (legacy SSE as fallback).
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! Endpoint patterns, Basic / Bearer auth and the IAM `grant_type=urn:ibm:params:oauth:grant-type:apikey` exchange come from
//! the Langflow components; no Confluent or IBM documentation page was opened.

use base64::Engine as _;
use futures::future::BoxFuture;
use weftra_core::wire::FrontendNode;
use weftra_core::RefreshContext;
use nexura_core::http::{HttpRequest, Method};
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use super::kit::*;
use crate::mcp_tools::{preset_response, preset_tools, HttpMode, Target};
use crate::options::BuiltinOptions;
use crate::util::*;

const DEFAULT_CLOUD: &str = "aws";
const DEFAULT_REGION: &str = "us-east-1";
const DEFAULT_IAM_URL: &str = "https://iam.cloud.ibm.com";

/// The shared control inputs of every preset (`preset_control_inputs`).
fn control_inputs(t: ComponentTemplate, tools: &[&str], info: &str) -> ComponentTemplate {
    t.input(InputSpec::dropdown("tool", "Tool", tools).value(json!("")).real_time_refresh().attr("refresh_button", json!(true)).info(info))
        .input(
            InputSpec::multiline("tool_arguments", "Tool Arguments (JSON)")
                .value(json!("{}"))
                .info("JSON object passed as the arguments of the selected tool when the Response output is used directly (for example {\"topic\": \"orders\"}). Ignored in Tool Mode, where the Agent supplies the arguments."),
        )
        .input(InputSpec::float("tool_execution_timeout", "Tool Execution Timeout (seconds)").value(json!(0.0)).advanced().info("Maximum time to wait for a tool call. Set to 0 to use the system-configured MCP timeout."))
        .input(InputSpec::bool("verify_ssl", "Verify SSL Certificate").value(json!(true)).advanced().info("Disable only for development against a self-signed endpoint."))
        .input(InputSpec::str("tool_mode_trigger", "").hidden().tool_mode())
        .output(OutputDef::new("response", "Response", FRAME).method("run_tool"))
        .output(OutputDef::new("tools", "Toolset", TOOL).method("to_toolkit").no_tool())
}

/// A bare identifier (letters, digits, `.`, `_`, `-`).
fn token(v: &str, label: &str) -> Result<String, ComponentError> {
    let t = v.trim();
    if t.is_empty() {
        return Err(ComponentError::build(format!("{label} is required.")));
    }
    let mut chars = t.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    if !first_ok || !t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(ComponentError::build(format!("{label} contains unsupported characters")));
    }
    Ok(t.to_owned())
}

async fn finish(o: &BuiltinOptions, c: &ComponentContext, out: &str, target: Target, secrets: Vec<String>) -> Result<FlowValue, ComponentError> {
    if out == "tools" {
        return Ok(FlowValue::Tools(preset_tools(o, &target, c, &secrets).await?));
    }
    preset_response(o, &target, c, &secrets).await
}

// ---------------------------------------------------------------------------------------------
// Confluent
// ---------------------------------------------------------------------------------------------

const CONFLUENT_TOOLS: &[&str] = &["list_topics", "get_metadata", "query_data"];

fn confluent_template() -> ComponentTemplate {
    let t = tpl(
        "ConfluentContextEngine",
        "Confluent Real-Time Context Engine",
        "confluent",
        "Confluent",
        "Give an Agent live, governed context from Kafka topics through Confluent's Real-Time Context Engine (MCP): list topics, inspect schemas, and query the latest data.",
    )
    .keywords(&["confluent", "kafka", "context engine", "mcp", "real-time", "streaming", "ibm"])
    .input(InputSpec::str("region", "Cloud Region").value(json!(DEFAULT_REGION)).required().info("Confluent Cloud region of the Kafka cluster (for example us-east-1). AWS regions only today."))
    .input(InputSpec::str("organization_id", "Organization ID").required().info("Confluent Cloud organization ID (from Organization settings)."))
    .input(InputSpec::str("environment_id", "Environment ID").required().info("Confluent Cloud environment ID (for example env-abc123)."))
    .input(InputSpec::str("kafka_cluster_id", "Kafka Cluster ID").required().info("Kafka cluster ID (for example lkc-abc123) whose topics have the Context Engine enabled."))
    .input(InputSpec::secret("api_key", "API Key").required().info("Confluent Cloud Global API key with read access to the cluster and Schema Registry."))
    .input(InputSpec::secret("api_secret", "API Secret").required().info("Secret paired with the API key."))
    .input(InputSpec::str("endpoint_override", "Endpoint Override").advanced().info("Full MCP endpoint URL. Leave empty to build it from the region and IDs; set it when Confluent publishes a different host for your cloud provider or region."))
    .input(InputSpec::str("cloud", "Cloud Provider").value(json!(DEFAULT_CLOUD)).advanced().info("Cloud provider segment of the endpoint host. The Context Engine is available on AWS today."));
    control_inputs(t, CONFLUENT_TOOLS, "Tool to run for the Response output. In Tool Mode all three tools are exposed to the Agent. Use the refresh button to re-read the tool list from the server.")
}

handler!(confluent_run, |o, c, out| {
    let key = need_secret(c, "api_key", "API Key")?;
    let secret = need_secret(c, "api_secret", "API Secret")?;
    let cluster = text_or(c, "kafka_cluster_id", "")?;
    let url = match opt(c, "endpoint_override")? {
        Some(u) => {
            check_user_url(o, &u, "https")?;
            u
        }
        None => {
            let region = token(&text_or(c, "region", DEFAULT_REGION)?, "Region")?;
            let cloud = token(&text_or(c, "cloud", DEFAULT_CLOUD)?, "Cloud")?;
            let org = token(&text_or(c, "organization_id", "")?, "Organization ID")?;
            let env = token(&text_or(c, "environment_id", "")?, "Environment ID")?;
            let lkc = token(&cluster, "Kafka cluster ID")?;
            format!("https://mcp.{region}.{cloud}.confluent.cloud/mcp/v1/context-engine/organizations/{org}/environments/{env}/kafka-clusters/{lkc}")
        }
    };
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{key}:{secret}"));
    let secrets = vec![key, secret, basic.clone()];
    let target = Target::Http { url, headers: vec![("Authorization".into(), format!("Basic {basic}"))], mode: HttpMode::Auto };
    finish(o, c, out, target, secrets).await
});

// ---------------------------------------------------------------------------------------------
// watsonx.data MCP
// ---------------------------------------------------------------------------------------------

const WATSONX_TOOLS: &[&str] = &["LIST_DOCUMENT_LIBRARY", "QUERY_DOCUMENT_LIBRARY", "LIST_DOCUMENT_SET", "QUERY_DOCUMENT_SET", "LIST_DATA_ASSETS", "QUERY_DATA_ASSETS"];

fn watsonx_template() -> ComponentTemplate {
    let t = tpl(
        "WatsonxDataMCP",
        "IBM watsonx.data MCP",
        "ibm",
        "WatsonxData",
        "Give an Agent access to IBM watsonx.data document libraries, document sets, and data assets through the watsonx.data remote MCP server.",
    )
    .keywords(&["ibm", "watsonx", "watsonx.data", "mcp", "document library", "lakehouse", "retrieval"])
    .input(InputSpec::str("instance_url", "watsonx.data Instance URL").required().info("Base URL of the watsonx.data instance (the /api/v2/mcp/ path is appended automatically)."))
    .input(dropdown("auth_mode", "Authentication", &["bearer_token", "ibm_iam_apikey"], "bearer_token").real_time_refresh().info("bearer_token: pass an access token as-is (IBM Cloud IAM token, or a CPD/Zen token for software). ibm_iam_apikey: exchange an IBM Cloud API key for a token before each connection."))
    .input(InputSpec::secret("bearer_token", "Bearer Token").info("Access token sent as Authorization: Bearer <token>."))
    .input(InputSpec::secret("api_key", "IBM Cloud API Key").hidden().info("IBM Cloud IAM API key (ibm_iam_apikey authentication)."))
    .input(InputSpec::str("iam_url", "IAM Endpoint").value(json!(DEFAULT_IAM_URL)).advanced().info("IBM Cloud IAM token endpoint used for the API-key exchange."))
    .input(InputSpec::str("endpoint_override", "Endpoint Override").advanced().info("Full MCP endpoint URL. Leave empty to build it from the instance URL."));
    control_inputs(t, WATSONX_TOOLS, "Tool to run for the Response output. In Tool Mode every server tool is exposed to the Agent. Use the refresh button to re-read the tool list from the server.")
}

fn require_https(url: &str, label: &str) -> Result<(), ComponentError> {
    if url.to_ascii_lowercase().starts_with("https://") {
        Ok(())
    } else {
        Err(ComponentError::build(format!("{label} must use https:// -- credentials are sent on every request.")))
    }
}

/// `https://<instance>/api/v2/mcp/` for a watsonx.data instance URL.
fn watsonx_mcp_url(instance: &str) -> Result<String, ComponentError> {
    let mut base = instance.trim().to_owned();
    if base.is_empty() {
        return Err(ComponentError::build("watsonx.data instance URL is required."));
    }
    if !base.contains("://") {
        base = format!("https://{base}");
    }
    require_https(&base, "watsonx.data instance URL")?;
    let base = base.trim_end_matches('/');
    Ok(if base.ends_with("/api/v2/mcp") { format!("{base}/") } else { format!("{base}/api/v2/mcp/") })
}

handler!(watsonx_run, |o, c, out| {
    let url = match opt(c, "endpoint_override")? {
        Some(u) => u,
        None => watsonx_mcp_url(&text_or(c, "instance_url", "")?)?,
    };
    require_https(&url, "MCP endpoint")?;
    check_user_url(o, &url, "https")?;
    let mut secrets = Vec::new();
    let token = if text_or(c, "auth_mode", "bearer_token")? == "ibm_iam_apikey" {
        let key = need_secret(c, "api_key", "IBM Cloud API Key")?;
        let iam = opt(c, "iam_url")?.unwrap_or_else(|| DEFAULT_IAM_URL.to_owned());
        require_https(&iam, "IBM Cloud IAM URL")?;
        check_user_url(o, &iam, "https")?;
        let body = format!("grant_type={}&apikey={}", enc("urn:ibm:params:oauth:grant-type:apikey"), enc(&key));
        let req = HttpRequest::new(Method::Post, format!("{}/identity/token", iam.trim_end_matches('/'))).header("Content-Type", "application/x-www-form-urlencoded").header("Accept", "application/json").body(body.into_bytes());
        let v = json_call(o, c, req, "IBM Cloud IAM", &[&key]).await?;
        secrets.push(key);
        v.get("access_token").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| ComponentError::build("IBM Cloud IAM did not return an access token."))?
    } else {
        need_secret(c, "bearer_token", "Bearer Token")?
    };
    secrets.push(token.clone());
    let target = Target::Http { url, headers: vec![("Authorization".into(), format!("Bearer {token}"))], mode: HttpMode::Auto };
    finish(o, c, out, target, secrets).await
});

/// Show the credential field of the selected authentication mode.
fn watsonx_refresh<'a>(_o: &'a BuiltinOptions, node: &'a mut FrontendNode, field: &'a str, value: &'a Value, _r: &'a RefreshContext) -> BoxFuture<'a, Result<(), ComponentError>> {
    Box::pin(async move {
        if field == "auth_mode" {
            let iam = value.as_str() == Some("ibm_iam_apikey");
            set_show(node, &["api_key"], iam);
            set_show(node, &["bearer_token"], !iam);
        }
        Ok(())
    })
}

/// Register the MCP presets.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, confluent_template(), confluent_run)).register(Def::new(o, watsonx_template(), watsonx_run).with_refresh(watsonx_refresh));
}
