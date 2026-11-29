//! `A2AAgent`: call an A2A (Agent-to-Agent) agent. External mode talks to a remote agent through
//! `nexura_a2a::A2aClient` (agent card at `/.well-known/agent-card.json`, then `message/send`); Internal mode runs
//! another flow of the same user that is published as an A2A agent (`FlowLoader::list_a2a`).

use std::time::Duration;

use futures::future::BoxFuture;
use nexura_a2a::{A2aClient, SendOptions};
use weftra_core::wire::FrontendNode;
use weftra_core::RefreshContext;
use serde_json::Value;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, InputKind, InputSpec, OutputDef, RunRequest};
use serde_json::json;

use super::kit::*;
use crate::options::BuiltinOptions;
use crate::util::*;

const CARD_SUFFIX: &str = "/.well-known/agent-card.json";
const DEPTH_VAR: &str = "__weftra_depth";
const MAX_FLOW_DEPTH: u32 = 5;

fn template() -> ComponentTemplate {
    tpl("A2AAgent", "A2A Agent", "models_and_agents", "bot", "Call an A2A (Agent-to-Agent) agent and return its reply. Pick an agent flow in this project, or point at a remote agent by its URL.")
        .input(tab("mode", "Mode", &["Internal", "External"], "External").real_time_refresh().info("Internal calls another agent flow in this project. External calls a remote agent by URL."))
        .input(InputSpec::dropdown("agent_name_selected", "Agent", &[]).hidden().real_time_refresh().info("An agent flow in this project (one with a chat input and a chat output)."))
        .input(InputSpec::message_text("agent_url", "Agent URL").real_time_refresh().info("The remote A2A agent's URL. Paste either its base URL or its /.well-known/agent-card.json URL."))
        .input(InputSpec::new("agent_card", "Agent card", InputKind::Other { class: "DataDisplayInput".into(), wire_type: "display".into() }).hidden().info("The remote agent's advertised card."))
        .input(InputSpec::multiline("input_value", "Message").required().tool_mode().info("The message to send to the agent."))
        .input(InputSpec::secret("api_key", "API Key").advanced().info("Optional API key sent as x-api-key, for agents that require it."))
        .input(InputSpec::int("timeout", "Timeout (s)").value(json!(60)).advanced().info("Maximum seconds to wait for the agent's reply."))
        .output(OutputDef::new("response", "Response", MSG).method("send_to_agent"))
}

/// The agent's base URL: a pasted card URL is cut back to its base.
fn base_url(raw: &str) -> String {
    let t = raw.trim().trim_end_matches('/');
    t.strip_suffix(CARD_SUFFIX).unwrap_or(t).to_owned()
}

async fn external(o: &BuiltinOptions, c: &ComponentContext) -> Result<String, ComponentError> {
    let raw = need(c, "agent_url", "Agent URL")?;
    let url = base_url(&raw);
    check_user_url(o, &url, "https").map_err(|e| ComponentError::build(format!("SSRF Protection: {e}")))?;
    let timeout = Duration::from_secs(int_or(c, "timeout", 60)?.max(1) as u64);
    let key = secret_opt(c, "api_key");
    let mut b = A2aClient::builder(url.clone(), net(o)).timeout(timeout);
    if let Some(k) = &key {
        b = b.header("x-api-key", k.clone());
    }
    let client = b.build().map_err(|e| ComponentError::build(format!("Failed to call A2A agent at {url}: {e}")))?;
    let text = need(c, "input_value", "Message")?;
    let secrets: Vec<&str> = key.iter().map(String::as_str).collect();
    let opts = SendOptions::default();
    let task = tokio::select! {
        r = client.send_text(&text, &opts) => r.map_err(|e| ComponentError::build(format!("Failed to call A2A agent at {url}: {}", scrub(&e.to_string(), &secrets))))?,
        () = c.cancelled() => return Err(ComponentError::Cancelled),
    };
    Ok(task.text)
}

async fn internal(o: &BuiltinOptions, c: &ComponentContext) -> Result<String, ComponentError> {
    let name = opt(c, "agent_name_selected")?.ok_or_else(|| ComponentError::build("Select an A2A agent to call."))?;
    let loader = o.flows.as_ref().ok_or_else(|| ComponentError::build("no flow loader is configured; cannot run another flow"))?;
    let published = loader.list_a2a(c.user_id()).await?;
    let mut matches = published.iter().filter(|f| f.name == name || f.id == name);
    let flow_id = match (matches.next(), matches.next()) {
        (Some(f), None) => f.id.clone(),
        _ => return Err(ComponentError::build(format!("Agent flow '{name}' is not published as an A2A agent in this project. Turn on 'Serve as an A2A agent' for it, or select another agent."))),
    };
    let engine = o.engine.get().ok_or_else(|| ComponentError::build("the flow engine is not bound to the component options"))?;
    let depth: u32 = c.get_variable(DEPTH_VAR).await.and_then(|d| d.parse().ok()).unwrap_or(0);
    if depth >= MAX_FLOW_DEPTH {
        return Err(ComponentError::build(format!("flows are nested more than {MAX_FLOW_DEPTH} levels deep (recursion?)")));
    }
    let flow = loader.load_flow_for(c.user_id(), &flow_id).await.map_err(|_| ComponentError::build(format!("Agent flow '{name}' could not be found.")))?;
    // the sub-run gets its own session so it never shares the caller's conversation state
    let session = if c.session_id.is_empty() { uuid::Uuid::new_v4().to_string() } else { format!("{}:a2a:{flow_id}", c.session_id) };
    let mut req = RunRequest { flow_id: Some(flow_id.clone()), input_value: Some(need(c, "input_value", "Message")?), input_type: "chat".into(), output_type: "chat".into(), session_id: Some(session), cancel: c.cancel_token(), ..RunRequest::default() };
    req.request_variables.insert(DEPTH_VAR.into(), (depth + 1).to_string());
    let resp = engine.run(&flow.data, req).await.map_err(|e| ComponentError::build(format!("flow '{name}' failed: {e}")))?;
    Ok(resp.text())
}

handler!(a2a_run, |o, c, _out| {
    let text = if text_or(c, "mode", "External")? == "Internal" { internal(o, c).await? } else { external(o, c).await? };
    let reply = if text.is_empty() { "No response received from the A2A agent.".to_owned() } else { text };
    Ok(message_value(reply))
});

/// Show the fields of the selected mode and list the user's published agents (Internal).
fn refresh<'a>(o: &'a BuiltinOptions, node: &'a mut FrontendNode, field: &'a str, value: &'a Value, rctx: &'a RefreshContext) -> BoxFuture<'a, Result<(), ComponentError>> {
    Box::pin(async move {
        if field != "mode" && !field.is_empty() && field != "agent_name_selected" {
            return Ok(());
        }
        let mode = if field == "mode" { value.as_str().map(str::to_owned) } else { node.field("mode").and_then(|f| f.value.get()).and_then(Value::as_str).map(str::to_owned) }.unwrap_or_else(|| "External".into());
        let internal = mode == "Internal";
        set_show(node, &["agent_name_selected"], internal);
        set_show(node, &["agent_url", "api_key", "timeout"], !internal);
        if internal {
            if let Some(loader) = &o.flows {
                if let Ok(list) = loader.list_a2a(rctx.user()).await {
                    set_options(node, "agent_name_selected", list.into_iter().map(|f| f.name).collect());
                }
            }
        }
        Ok(())
    })
}

/// Register `A2AAgent`.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, template(), a2a_run).with_refresh(refresh));
}
