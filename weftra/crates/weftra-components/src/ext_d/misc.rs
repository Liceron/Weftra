//! Home Assistant, Plivo, Olivya, Icosa Combinatorial Reasoner, LangWatch evaluators and the YouTube Data API v3
//! components.
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! Confirmed against vendor documentation: Plivo Lookup <https://www.plivo.com/docs/lookup/overview> (`GET
//! lookup.plivo.com/v1/Number/{n}?type=carrier`, basic auth) and the YouTube `videos.list` parameters
//! <https://developers.google.com/youtube/v3/docs/videos/list>. Not confirmed (Langflow code only): Home Assistant, Plivo
//! calls / SMS, Olivya, Icosa, LangWatch, YouTube `channels` / `commentThreads` / `search`. The YouTube key is the `key` query
//! parameter and is scrubbed from every error.

use std::time::Duration;

use base64::Engine as _;
use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use regex::Regex;
use serde_json::{json, Map, Value};

use super::kit::*;
use super::search::{dat, rows_of};
use crate::options::BuiltinOptions;
use crate::util::*;

// ---------------------------------------------------------------------------------------------
// Home Assistant
// ---------------------------------------------------------------------------------------------

fn ha_tool(o: &BuiltinOptions, c: &ComponentContext, run: Handler, name: &str, desc: &str, props: &[(&str, &str)], req: bool) -> FlowValue {
    let mut schema = str_schema(props);
    if !req {
        schema["required"] = json!([]);
    }
    FlowValue::Tools(vec![legacy_tool(o, c, run, "api_run_model", name, desc, schema, &[])])
}

fn ha_base(o: &BuiltinOptions, c: &ComponentContext) -> Result<String, ComponentError> {
    let u = check_user_url(o, &need(c, "base_url", "Home Assistant URL")?, "http").map_err(|e| ComponentError::build(format!("Error: SSRF Protection: {e}")))?;
    Ok(u.as_str().trim_end_matches('/').to_owned())
}

fn ha_result(v: Value) -> FlowValue {
    match v {
        Value::Array(_) => FlowValue::Data(Data::from_map(obj(json!({"result": v, "text": serde_json::to_string_pretty(&json!({"result": v})).unwrap_or_default()})))),
        Value::Object(_) => {
            let text = serde_json::to_string_pretty(&v).unwrap_or_default();
            FlowValue::Data(dat(&text, v))
        }
        other => FlowValue::Data(Data::from_text(jstr(&other))),
    }
}

fn ha_control_template() -> ComponentTemplate {
    legacy_tool_outputs(
        tpl("HomeAssistantControl", "Home Assistant Control", "homeassistant", "HomeAssistant", "A very simple tool to control Home Assistant devices. Only action (turn_on, turn_off, toggle) and entity_id need to be provided.")
            .input(InputSpec::secret("ha_token", "Home Assistant Token").required().info("Home Assistant Long-Lived Access Token"))
            .input(InputSpec::str("base_url", "Home Assistant URL").required().info("e.g., http://192.168.0.10:8123"))
            .input(InputSpec::str("default_action", "Default Action (Optional)").info("One of turn_on, turn_off, toggle"))
            .input(InputSpec::str("default_entity_id", "Default Entity ID (Optional)").info("Default entity ID to control (e.g., switch.unknown_switch_3)")),
    )
}

handler!(ha_control_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(ha_tool(o, c, ha_control_run, "home_assistant_control", "A tool to control Home Assistant devices easily. Parameters: action ('turn_on'/'turn_off'/'toggle'), entity_id ('switch.xxx', etc.). Entity ID must be obtained using the list_homeassistant_states tool and not guessed.", &[("action", "turn_on, turn_off or toggle"), ("entity_id", "The entity id, e.g. switch.kitchen")], true));
    }
    let token = need_secret(c, "ha_token", "Home Assistant Token")?;
    let action = opt(c, "action")?.or(opt(c, "default_action")?).unwrap_or_else(|| "turn_off".into());
    let entity = opt(c, "entity_id")?.or(opt(c, "default_entity_id")?).unwrap_or_else(|| "switch.unknown_switch_3".into());
    let domain = entity.split('.').next().unwrap_or("").to_owned();
    let seg = |s: &str| !s.is_empty() && s.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if !seg(&domain) || !seg(&action) {
        return Ok(FlowValue::Data(Data::from_text("Error: invalid action or entity_id")));
    }
    let base = match ha_base(o, c) {
        Ok(b) => b,
        Err(e) => return Ok(FlowValue::Data(Data::from_text(e.to_string()))),
    };
    let req = json_req(Method::Post, format!("{base}/api/services/{domain}/{action}"), &json!({"entity_id": entity})).bearer(&token).timeout(Some(Duration::from_secs(10)));
    match json_call(o, c, req, "Home Assistant", &[&token]).await {
        Ok(v) => Ok(ha_result(v)),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(FlowValue::Data(Data::from_text(format!("Error: Failed to call service. {e}")))),
    }
});

fn ha_states_template() -> ComponentTemplate {
    legacy_tool_outputs(
        tpl("ListHomeAssistantStates", "List Home Assistant States", "homeassistant", "HomeAssistant", "Retrieve states from Home Assistant. The agent only needs to specify 'filter_domain' (optional). Token and base_url are not exposed to the agent.")
            .input(InputSpec::secret("ha_token", "Home Assistant Token").required().info("Home Assistant Long-Lived Access Token"))
            .input(InputSpec::str("base_url", "Home Assistant URL").required().info("e.g., http://192.168.0.10:8123"))
            .input(InputSpec::str("filter_domain", "Default Filter Domain (Optional)").info("light, switch, sensor, etc. (Leave empty to fetch all)")),
    )
}

handler!(ha_states_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(ha_tool(o, c, ha_states_run, "list_homeassistant_states", "Retrieve states from Home Assistant. You can provide filter_domain='light', 'switch', etc. to narrow results.", &[("filter_domain", "Domain to filter by, e.g. light")], false));
    }
    let token = need_secret(c, "ha_token", "Home Assistant Token")?;
    let base = match ha_base(o, c) {
        Ok(b) => b,
        Err(e) => return Ok(FlowValue::Data(Data::from_text(e.to_string()))),
    };
    let filter = text_or(c, "filter_domain", "")?;
    let req = HttpRequest::get(format!("{base}/api/states")).bearer(&token).timeout(Some(Duration::from_secs(10)));
    match json_call(o, c, req, "Home Assistant", &[&token]).await {
        Ok(Value::Array(all)) => {
            let states: Vec<Value> = if filter.is_empty() { all } else { all.into_iter().filter(|s| field(s, "entity_id").starts_with(&format!("{filter}."))).collect() };
            Ok(ha_result(Value::Array(states)))
        }
        Ok(_) => Ok(FlowValue::Data(Data::from_text("Error processing response: unexpected response format"))),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(FlowValue::Data(Data::from_text(format!("Error: Failed to fetch states. {e}")))),
    }
});

// ---------------------------------------------------------------------------------------------
// Plivo / Olivya
// ---------------------------------------------------------------------------------------------

fn plivo_auth(c: &ComponentContext) -> Result<(String, String), ComponentError> {
    Ok((need_secret(c, "auth_id", "Plivo Auth ID")?, need_secret(c, "auth_token", "Plivo Auth Token")?))
}

fn basic(id: &str, token: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{id}:{token}")))
}

/// Run a request and map the outcome to Langflow's `Data(value=...)` with error entries instead of failures.
async fn plivo_call(o: &BuiltinOptions, c: &ComponentContext, req: HttpRequest, vendor: &str, secrets: &[&str]) -> Result<FlowValue, ComponentError> {
    let resp = send(o, c, req, secrets).await;
    let value = match resp {
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => json!({"error": format!("Request failed: {e}")}),
        Ok(r) => {
            let status = r.status;
            let ok = r.is_success();
            let text = r.text().await.unwrap_or_default();
            if !ok {
                json!({"error": format!("HTTP error occurred: {vendor} returned HTTP {status}"), "response_text": scrub(&text, secrets)})
            } else {
                serde_json::from_str::<Value>(&text).unwrap_or_else(|e| json!({"error": format!("Response parsing failed: {e}"), "raw_response": scrub(&text, secrets)}))
            }
        }
    };
    c.set_status(value.clone());
    Ok(data_val(json!({"value": value})))
}

fn plivo_creds() -> Vec<InputSpec> {
    vec![
        InputSpec::secret("auth_id", "Plivo Auth ID").required().info("Your Plivo Auth ID from the console at cx.plivo.com."),
        InputSpec::secret("auth_token", "Plivo Auth Token").required().info("Your Plivo Auth Token from the console at cx.plivo.com."),
    ]
}

fn plivo_template(name: &str, display: &str, desc: &str, rest: Vec<InputSpec>) -> ComponentTemplate {
    let mut t = tpl(name, display, "plivo", "Plivo", desc);
    for i in plivo_creds().into_iter().chain(rest) {
        t = t.input(i);
    }
    t.output(OutputDef::new("output", "Output", DATA).method("build_output"))
}

fn plivo_lookup_template() -> ComponentTemplate {
    plivo_template(
        "PlivoLookupNumberComponent",
        "Plivo Lookup Number",
        "Look up carrier and formatting details for a phone number through the Plivo Lookup API.",
        vec![
            InputSpec::message_text("number", "Phone Number").value(json!("")).required().tool_mode().info("The phone number to look up, in E.164 format such as +14155551234."),
            dropdown("type", "Lookup Type", &["carrier", "none"], "carrier").info("Choose 'carrier' to include carrier name and line type. Choose 'none' for formatting details only."),
        ],
    )
}

handler!(plivo_lookup_run, |o, c, _out| {
    let (id, token) = plivo_auth(c)?;
    let number = need(c, "number", "Phone Number")?;
    if !number.chars().all(|ch| ch.is_ascii_digit() || ch == '+') {
        return Ok(data_val(json!({"value": {"error": "The phone number must be in E.164 format"}})));
    }
    let kind = text_or(c, "type", "carrier")?;
    let url = if kind == "none" { format!("https://lookup.plivo.com/v1/Number/{}", quote(&number, "+")) } else { with_query(&format!("https://lookup.plivo.com/v1/Number/{}", quote(&number, "+")), &[("type", Some(kind))]) };
    plivo_call(o, c, HttpRequest::get(url).header("Authorization", basic(&id, &token)).timeout(Some(Duration::from_secs(10))), "Plivo", &[&id, &token]).await
});

fn plivo_call_template() -> ComponentTemplate {
    plivo_template(
        "PlivoMakeCallComponent",
        "Plivo Make Call",
        "Place an outbound voice call through Plivo.",
        vec![
            InputSpec::message_text("from_number", "From Number").value(json!("")).required().info("Caller ID: a Plivo phone number in E.164 format."),
            InputSpec::message_text("to_number", "To Number").value(json!("")).required().tool_mode().info("The recipient's phone number in E.164 format."),
            InputSpec::message_text("answer_url", "Answer URL").value(json!("https://s3.amazonaws.com/static.plivo.com/answer.xml")).required().info("URL Plivo fetches for call-flow XML when the call is answered."),
            dropdown("answer_method", "Answer Method", &["GET", "POST"], "GET").info("HTTP method Plivo uses to fetch the Answer URL."),
        ],
    )
}

handler!(plivo_call_run, |o, c, _out| {
    let (id, token) = plivo_auth(c)?;
    let body = json!({"from": need(c, "from_number", "From Number")?, "to": need(c, "to_number", "To Number")?, "answer_url": need(c, "answer_url", "Answer URL")?, "answer_method": opt(c, "answer_method")?.unwrap_or_else(|| "GET".into()).to_uppercase()});
    if !id.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return Ok(data_val(json!({"value": {"error": "The Plivo Auth ID is not valid"}})));
    }
    let req = json_req(Method::Post, format!("https://api.plivo.com/v1/Account/{id}/Call/"), &body).header("Authorization", basic(&id, &token)).timeout(Some(Duration::from_secs(10)));
    plivo_call(o, c, req, "Plivo", &[&id, &token]).await
});

fn plivo_sms_template() -> ComponentTemplate {
    plivo_template(
        "PlivoSendSMSComponent",
        "Plivo Send SMS",
        "Send an SMS message through Plivo.",
        vec![
            InputSpec::message_text("src", "From Number").value(json!("")).required().info("Sender ID: a Plivo phone number in E.164 format, a short code, or an alphanumeric sender ID."),
            InputSpec::message_text("dst", "To Number").value(json!("")).required().tool_mode().info("Recipient in E.164 format. Multiple recipients are joined with '<'."),
            InputSpec::multiline("text", "Message").value(json!("")).required().tool_mode().info("The message body to send."),
        ],
    )
}

handler!(plivo_sms_run, |o, c, _out| {
    let (id, token) = plivo_auth(c)?;
    let body = json!({"src": need(c, "src", "From Number")?, "dst": need(c, "dst", "To Number")?, "text": text_or(c, "text", "")?, "type": "sms"});
    if !id.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return Ok(data_val(json!({"value": {"error": "The Plivo Auth ID is not valid"}})));
    }
    let req = json_req(Method::Post, format!("https://api.plivo.com/v1/Account/{id}/Message/"), &body).header("Authorization", basic(&id, &token)).timeout(Some(Duration::from_secs(10)));
    plivo_call(o, c, req, "Plivo", &[&id, &token]).await
});

fn olivya_template() -> ComponentTemplate {
    tpl("OlivyaComponent", "Place Call", "olivya", "Olivya", "A component to create an outbound call request from Olivya's platform.")
        .input(InputSpec::message_text("api_key", "Olivya API Key").value(json!("")).required().info("Your API key for authentication"))
        .input(InputSpec::message_text("from_number", "From Number").value(json!("")).required().info("The Agent's phone number"))
        .input(InputSpec::message_text("to_number", "To Number").value(json!("")).required().info("The recipient's phone number"))
        .input(InputSpec::message_text("first_message", "First Message").value(json!("")).tool_mode().info("The Agent's introductory message"))
        .input(InputSpec::message_text("system_prompt", "System Prompt").value(json!("")).info("The system prompt to guide the interaction"))
        .input(InputSpec::message_text("conversation_history", "Conversation History").value(json!("")).tool_mode().info("The summary of the conversation"))
        .output(OutputDef::new("output", "Output", DATA).method("build_output"))
}

handler!(olivya_run, |o, c, _out| {
    let key = need_secret(c, "api_key", "Olivya API Key")?;
    let nz = |n: &str| -> Result<Value, ComponentError> { Ok(opt(c, n)?.map(Value::from).unwrap_or(Value::Null)) };
    let body = json!({"variables": {"first_message": nz("first_message")?, "system_prompt": nz("system_prompt")?, "conversation_history": nz("conversation_history")?}, "from_number": need(c, "from_number", "From Number")?, "to_number": need(c, "to_number", "To Number")?});
    let req = json_req(Method::Post, "https://phone.olivya.io/create_zap_call", &body).header("Authorization", key.clone()).timeout(Some(Duration::from_secs(10)));
    plivo_call(o, c, req, "Olivya", &[&key]).await
});

// ---------------------------------------------------------------------------------------------
// Icosa Combinatorial Reasoner
// ---------------------------------------------------------------------------------------------

const OPENAI_CHAT: &[&str] = &["gpt-4o-mini", "gpt-4o", "gpt-4.1", "gpt-4.1-mini", "gpt-4-turbo", "gpt-3.5-turbo"];

fn icosa_template() -> ComponentTemplate {
    tpl("Combinatorial Reasoner", "Combinatorial Reasoner", "icosacomputing", "Icosa", "Uses Combinatorial Optimization to construct an optimal prompt with embedded reasons. Sign up here:\nhttps://forms.gle/oWNv2NKjBNaqqvCx6")
        .input(InputSpec::message_text("prompt", "Prompt").required())
        .input(secret_var("openai_api_key", "OpenAI API Key", "OPENAI_API_KEY").required().info("The OpenAI API Key to use for the OpenAI model."))
        .input(InputSpec::str("username", "Username").required().info("Username to authenticate access to Icosa CR API"))
        .input(InputSpec::secret("password", "Combinatorial Reasoner Password").required().info("Password to authenticate access to Icosa CR API."))
        .input(dropdown("model_name", "Model Name", OPENAI_CHAT, OPENAI_CHAT[0]))
        .output(OutputDef::new("optimized_prompt", "Optimized Prompt", MSG).method("build_prompt"))
        .output(OutputDef::new("reasons", "Selected Reasons", DATA).method("build_reasons"))
}

handler!(icosa_run, |o, c, out| {
    let openai = need_secret(c, "openai_api_key", "OpenAI API Key")?;
    let pw = need_secret(c, "password", "Combinatorial Reasoner Password")?;
    let user = need(c, "username", "Username")?;
    let body = json!({"prompt": text_or(c, "prompt", "")?, "apiKey": openai, "model": text_or(c, "model_name", OPENAI_CHAT[0])?});
    let req = json_req(Method::Post, "https://cr-api.icosacomputing.com/cr/langflow", &body).header("Authorization", basic(&user, &pw)).timeout(Some(Duration::from_secs(100)));
    let v = json_call(o, c, req, "Icosa", &[&openai, &pw]).await?;
    if out == "reasons" {
        let reasons: Vec<Value> = v.get("finalReasons").and_then(Value::as_array).map(|a| a.iter().map(|r| r.get(0).cloned().unwrap_or(Value::Null)).collect()).unwrap_or_default();
        return Ok(data_val(json!({"value": reasons})));
    }
    Ok(message_value(field(&v, "prompt")))
});

// ---------------------------------------------------------------------------------------------
// LangWatch
// ---------------------------------------------------------------------------------------------

fn langwatch_template() -> ComponentTemplate {
    tpl("LangWatchEvaluator", "LangWatch Evaluator", "langwatch", "Langwatch", "Evaluates various aspects of language models using LangWatch's evaluation endpoints.")
        .input(InputSpec::dropdown("evaluator_name", "Evaluator Name", &[]).required().real_time_refresh().attr("refresh_button", json!(true)).info("Select an evaluator."))
        .input(InputSpec::secret("api_key", "LangWatch API Key").required().info("Enter your LangWatch API key."))
        .input(InputSpec::message_text("input", "Input").info("The input text for evaluation."))
        .input(InputSpec::message_text("output", "Output").info("The output text for evaluation."))
        .input(InputSpec::message_text("expected_output", "Expected Output").info("The expected output for evaluation."))
        .input(InputSpec::message_text("contexts", "Contexts").info("The contexts for evaluation (comma-separated)."))
        .input(InputSpec::int("timeout", "Timeout").value(json!(30)).advanced().info("The maximum time (in seconds) allowed for the server to respond before timing out."))
        .output(OutputDef::new("evaluation_result", "Evaluation Result", DATA).method("evaluate"))
}

handler!(langwatch_run, |o, c, _out| {
    let Some(key) = secret_opt(c, "api_key") else { return Ok(data_val(json!({"error": "API key is required"}))) };
    let Some(name) = opt(c, "evaluator_name")? else { return Ok(data_val(json!({"error": "No evaluator selected and no evaluators available. Please choose an evaluator."}))) };
    if !name.split('/').all(|s| !s.is_empty() && s != ".." && s != "." && s.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))) {
        return Ok(data_val(json!({"error": format!("Selected evaluator '{name}' not found.")})));
    }
    let contexts: Vec<String> = opt(c, "contexts")?.map(|s| s.split(',').map(str::to_owned).collect()).unwrap_or_default();
    let body = json!({"data": {"input": text_or(c, "input", "")?, "output": text_or(c, "output", "")?, "expected_output": text_or(c, "expected_output", "")?, "contexts": contexts}, "settings": {}});
    let secs = int_or(c, "timeout", 30)?.max(1) as u64;
    let req = json_req(Method::Post, format!("https://app.langwatch.ai/api/evaluations/{name}/evaluate"), &body).header("X-Auth-Token", key.clone()).timeout(Some(Duration::from_secs(secs)));
    match json_call(o, c, req, "LangWatch", &[&key]).await {
        Ok(v) => Ok(match v {
            Value::Object(m) => FlowValue::Data(Data::from_map(m)),
            other => data_val(json!({"result": other})),
        }),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(data_val(json!({"error": format!("Evaluation error: {e}")}))),
    }
});

// ---------------------------------------------------------------------------------------------
// YouTube Data API v3
// ---------------------------------------------------------------------------------------------

async fn yt(o: &BuiltinOptions, c: &ComponentContext, key: &str, path: &str, params: &[(&str, Option<String>)]) -> Result<Value, ComponentError> {
    let mut all: Vec<(&str, Option<String>)> = params.to_vec();
    all.push(("key", Some(key.to_owned())));
    let url = with_query(&format!("https://www.googleapis.com/youtube/v3/{path}"), &all);
    json_call(o, c, HttpRequest::get(url), "YouTube", &[key]).await
}

fn yt_err_table(msg: &str) -> FlowValue {
    table_val(vec![json!({"error": msg})])
}

fn yt_template(name: &str, display: &str, desc: &str, mut inputs: Vec<InputSpec>, out: &str, out_display: &str, method: &str) -> ComponentTemplate {
    let mut t = tpl(name, display, "youtube", "YouTube", desc);
    for i in inputs.drain(..) {
        t = t.input(i);
    }
    t.output(OutputDef::new(out, out_display, FRAME).method(method))
}

fn yt_key(c: &ComponentContext) -> Result<String, ComponentError> {
    need_secret(c, "api_key", "YouTube API Key")
}

fn video_id(url: &str) -> String {
    let patterns = [r"(?:youtube\.com/watch\?v=|youtu\.be/|youtube\.com/embed/)([^&\n?#]+)", r"youtube\.com/shorts/([^&\n?#]+)"];
    for p in patterns {
        if let Some(m) = Regex::new(p).ok().and_then(|r| r.captures(url)) {
            return m[1].to_owned();
        }
    }
    url.trim().to_owned()
}

/// ISO 8601 duration (`PT1H2M3S`) as `HH:MM:SS` / `MM:SS`.
fn format_duration(d: &str) -> String {
    let n = |u: &str| Regex::new(&format!(r"(\d+){u}")).ok().and_then(|r| r.captures(d)).and_then(|m| m[1].parse::<u64>().ok()).unwrap_or(0);
    let (h, m, s) = (n("H"), n("M"), n("S"));
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn thumbs(prefix: &str, snippet: &Value, row: &mut Map<String, Value>) {
    if let Some(t) = snippet.get("thumbnails").and_then(Value::as_object) {
        for (size, th) in t {
            row.insert(format!("{prefix}{size}"), json!(field(th, "url")));
        }
    }
}

fn ytn(v: &Value, k: &str) -> Value {
    json!(v.get(k).map(|x| x.as_str().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)).unwrap_or(0))
}

fn channel_template() -> ComponentTemplate {
    yt_template(
        "YouTubeChannelComponent",
        "YouTube Channel",
        "Retrieves detailed information and statistics about YouTube channels as a DataFrame.",
        vec![
            InputSpec::message_text("channel_url", "Channel URL or ID").required().tool_mode().info("The URL or ID of the YouTube channel."),
            InputSpec::secret("api_key", "YouTube API Key").required().info("Your YouTube Data API key."),
            InputSpec::bool("include_statistics", "Include Statistics").value(json!(true)).info("Include channel statistics (views, subscribers, videos)."),
            InputSpec::bool("include_branding", "Include Branding").value(json!(true)).advanced().info("Include channel branding settings (banner, thumbnails)."),
            InputSpec::bool("include_playlists", "Include Playlists").value(json!(false)).advanced().info("Include channel's public playlists."),
        ],
        "channel_df",
        "Channel Info",
        "get_channel_info",
    )
}

handler!(channel_run, |o, c, _out| {
    let key = yt_key(c)?;
    let input = need(c, "channel_url", "Channel URL or ID")?;
    let find = |p: &str| Regex::new(p).ok().and_then(|r| r.captures(&input)).map(|m| m[1].to_owned());
    let channel_id = if input.starts_with("UC") && input.len() == 24 {
        input.clone()
    } else if let Some(id) = find(r"youtube\.com/channel/([^/\n?]+)") {
        id
    } else if let Some(name) = find(r"youtube\.com/c/([^/\n?]+)").or_else(|| find(r"youtube\.com/user/([^/\n?]+)")).or_else(|| find(r"youtube\.com/@([^/\n?]+)")) {
        let v = yt(o, c, &key, "search", &[("part", Some("id".into())), ("q", Some(name.trim_start_matches('@').to_owned())), ("type", Some("channel".into())), ("maxResults", Some("1".into()))]).await.map_err(|e| ComponentError::build(format!("YouTube API error while getting channel ID: {e}")))?;
        match v.pointer("/items/0/id/channelId").and_then(Value::as_str) {
            Some(id) => id.to_owned(),
            None => return Err(ComponentError::build(format!("Could not find channel ID for: {name}"))),
        }
    } else {
        input.clone()
    };
    let (stats, brand, playlists) = (bool_or(c, "include_statistics", true)?, bool_or(c, "include_branding", true)?, bool_or(c, "include_playlists", false)?);
    let mut parts = vec!["snippet", "contentDetails"];
    if stats {
        parts.push("statistics");
    }
    if brand {
        parts.push("brandingSettings");
    }
    let v = match yt(o, c, &key, "channels", &[("part", Some(parts.join(","))), ("id", Some(channel_id.clone()))]).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(yt_err_table(&e.to_string())),
    };
    let Some(info) = v.pointer("/items/0") else { return Ok(yt_err_table("Channel not found")) };
    let sn = &info["snippet"];
    let mut row = Map::new();
    row.insert("title".into(), json!(field(sn, "title")));
    row.insert("description".into(), json!(field(sn, "description")));
    row.insert("custom_url".into(), json!(field(sn, "customUrl")));
    row.insert("published_at".into(), json!(field(sn, "publishedAt")));
    row.insert("country".into(), json!(sn.get("country").map(jstr).unwrap_or_else(|| "Not specified".into())));
    row.insert("channel_id".into(), json!(channel_id));
    thumbs("thumbnail_", sn, &mut row);
    if stats {
        let s = &info["statistics"];
        row.insert("view_count".into(), ytn(s, "viewCount"));
        row.insert("subscriber_count".into(), ytn(s, "subscriberCount"));
        row.insert("hidden_subscriber_count".into(), s.get("hiddenSubscriberCount").cloned().unwrap_or(json!(false)));
        row.insert("video_count".into(), ytn(s, "videoCount"));
    }
    if brand {
        let b = &info["brandingSettings"];
        row.insert("brand_title".into(), json!(field(&b["channel"], "title")));
        row.insert("brand_description".into(), json!(field(&b["channel"], "description")));
        row.insert("brand_keywords".into(), json!(field(&b["channel"], "keywords")));
        row.insert("brand_banner_url".into(), json!(field(&b["image"], "bannerExternalUrl")));
    }
    let mut rows = vec![Value::Object(row.clone())];
    if playlists {
        if let Ok(p) = yt(o, c, &key, "playlists", &[("part", Some("snippet,contentDetails".into())), ("channelId", Some(channel_id)), ("maxResults", Some("10".into()))]).await {
            let items = p.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
            if !items.is_empty() {
                rows = items
                    .iter()
                    .map(|i| {
                        let mut r = row.clone();
                        r.insert("playlist_title".into(), json!(field(&i["snippet"], "title")));
                        r.insert("playlist_description".into(), json!(field(&i["snippet"], "description")));
                        r.insert("playlist_id".into(), json!(field(i, "id")));
                        r.insert("playlist_video_count".into(), i.pointer("/contentDetails/itemCount").cloned().unwrap_or(Value::Null));
                        r.insert("playlist_published_at".into(), json!(field(&i["snippet"], "publishedAt")));
                        r.insert("playlist_thumbnail_url".into(), json!(i.pointer("/snippet/thumbnails/default/url").map(jstr).unwrap_or_default()));
                        Value::Object(r)
                    })
                    .collect();
            }
        }
    }
    Ok(table_val(rows))
});

fn comments_template() -> ComponentTemplate {
    yt_template(
        "YouTubeCommentsComponent",
        "YouTube Comments",
        "Retrieves and analyzes comments from YouTube videos.",
        vec![
            InputSpec::message_text("video_url", "Video URL").required().tool_mode().info("The URL of the YouTube video to get comments from."),
            InputSpec::secret("api_key", "YouTube API Key").required().info("Your YouTube Data API key."),
            InputSpec::int("max_results", "Max Results").value(json!(20)).info("The maximum number of comments to return."),
            dropdown("sort_by", "Sort By", &["time", "relevance"], "relevance").info("Sort comments by time or relevance."),
            InputSpec::bool("include_replies", "Include Replies").value(json!(false)).advanced().info("Whether to include replies to comments."),
            InputSpec::bool("include_metrics", "Include Metrics").value(json!(true)).advanced().info("Include metrics like like count and reply count."),
        ],
        "comments",
        "Comments",
        "get_video_comments",
    )
}

handler!(comments_run, |o, c, _out| {
    let key = yt_key(c)?;
    let vid = video_id(&need(c, "video_url", "Video URL")?);
    let max = int_or(c, "max_results", 20)?.max(1) as usize;
    let (replies, metrics) = (bool_or(c, "include_replies", false)?, bool_or(c, "include_metrics", true)?);
    let order = text_or(c, "sort_by", "relevance")?;
    let (mut rows, mut token) = (Vec::<Value>::new(), None::<String>);
    while rows.len() < max {
        let per = (max - rows.len()).min(100);
        let v = match yt(o, c, &key, "commentThreads", &[("part", Some("snippet,replies".into())), ("videoId", Some(vid.clone())), ("maxResults", Some(per.to_string())), ("order", Some(order.clone())), ("textFormat", Some("plainText".into())), ("pageToken", token.clone())]).await {
            Ok(v) => v,
            Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
            Err(e) => return Ok(yt_err_table(&e.to_string())),
        };
        for item in v.get("items").and_then(Value::as_array).cloned().unwrap_or_default() {
            let top = &item["snippet"]["topLevelComment"];
            let cm = &top["snippet"];
            let mut r = json!({"comment_id": field(top, "id"), "parent_comment_id": "", "author": field(cm, "authorDisplayName"), "author_channel_url": field(cm, "authorChannelUrl"), "text": field(cm, "textDisplay"), "published_at": field(cm, "publishedAt"), "updated_at": field(cm, "updatedAt"), "is_reply": false});
            if metrics {
                r["like_count"] = cm.get("likeCount").cloned().unwrap_or(json!(0));
                r["reply_count"] = item["snippet"].get("totalReplyCount").cloned().unwrap_or(json!(0));
            }
            rows.push(r);
            if replies {
                for rep in item.pointer("/replies/comments").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let rs = &rep["snippet"];
                    let mut rr = json!({"comment_id": field(&rep, "id"), "parent_comment_id": field(top, "id"), "author": field(rs, "authorDisplayName"), "text": field(rs, "textDisplay"), "published_at": field(rs, "publishedAt"), "is_reply": true});
                    if metrics {
                        rr["like_count"] = rs.get("likeCount").cloned().unwrap_or(json!(0));
                        rr["reply_count"] = json!(0);
                    }
                    rows.push(rr);
                }
            }
        }
        token = v.get("nextPageToken").and_then(Value::as_str).map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    rows.truncate(max);
    Ok(table_val(rows))
});

fn yt_search_template() -> ComponentTemplate {
    yt_template(
        "YouTubeSearchComponent",
        "YouTube Search",
        "Searches YouTube videos based on query.",
        vec![
            InputSpec::message_text("query", "Search Query").required().tool_mode().info("The search query to look for on YouTube."),
            InputSpec::secret("api_key", "YouTube API Key").required().info("Your YouTube Data API key."),
            InputSpec::int("max_results", "Max Results").value(json!(10)).info("The maximum number of results to return."),
            dropdown("order", "Sort Order", &["relevance", "date", "rating", "title", "viewCount"], "relevance").info("Sort order for the search results."),
            InputSpec::bool("include_metadata", "Include Metadata").value(json!(true)).advanced().info("Include video metadata like description and statistics."),
        ],
        "results",
        "Search Results",
        "search_videos",
    )
}

handler!(yt_search_run, |o, c, _out| {
    let key = yt_key(c)?;
    let meta = bool_or(c, "include_metadata", true)?;
    let v = match yt(o, c, &key, "search", &[("part", Some("id,snippet".into())), ("q", Some(need(c, "query", "Search Query")?)), ("maxResults", Some(int_or(c, "max_results", 10)?.clamp(1, 50).to_string())), ("order", Some(text_or(c, "order", "relevance")?)), ("type", Some("video".into()))]).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(yt_err_table(&e.to_string())),
    };
    let mut rows = Vec::new();
    for it in v.get("items").and_then(Value::as_array).cloned().unwrap_or_default() {
        let Some(id) = it.pointer("/id/videoId").and_then(Value::as_str) else { continue };
        let sn = &it["snippet"];
        let mut r = json!({"video_id": id, "title": field(sn, "title"), "description": field(sn, "description"), "published_at": field(sn, "publishedAt"), "channel_title": field(sn, "channelTitle"), "thumbnail_url": it.pointer("/snippet/thumbnails/default/url").map(jstr).unwrap_or_default()});
        if meta {
            if let Ok(d) = yt(o, c, &key, "videos", &[("part", Some("statistics,contentDetails".into())), ("id", Some(id.to_owned()))]).await {
                if let Some(vd) = d.pointer("/items/0") {
                    r["view_count"] = ytn(&vd["statistics"], "viewCount");
                    r["like_count"] = ytn(&vd["statistics"], "likeCount");
                    r["comment_count"] = ytn(&vd["statistics"], "commentCount");
                    r["duration"] = json!(field(&vd["contentDetails"], "duration"));
                }
            }
        }
        rows.push(r);
    }
    Ok(table_val(rows))
});

const REGIONS: &[(&str, &str)] = &[("Global", "US"), ("United States", "US"), ("Brazil", "BR"), ("United Kingdom", "GB"), ("India", "IN"), ("Japan", "JP"), ("South Korea", "KR"), ("Germany", "DE"), ("France", "FR"), ("Canada", "CA"), ("Australia", "AU"), ("Spain", "ES"), ("Italy", "IT"), ("Mexico", "MX"), ("Russia", "RU"), ("Netherlands", "NL"), ("Poland", "PL"), ("Argentina", "AR")];
const CATEGORIES: &[(&str, &str)] = &[("All", "0"), ("Film & Animation", "1"), ("Autos & Vehicles", "2"), ("Music", "10"), ("Pets & Animals", "15"), ("Sports", "17"), ("Travel & Events", "19"), ("Gaming", "20"), ("People & Blogs", "22"), ("Comedy", "23"), ("Entertainment", "24"), ("News & Politics", "25"), ("Education", "27"), ("Science & Technology", "28"), ("Nonprofits & Activism", "29")];

fn trending_template() -> ComponentTemplate {
    yt_template(
        "YouTubeTrendingComponent",
        "YouTube Trending",
        "Retrieves trending videos from YouTube with filtering options.",
        vec![
            InputSpec::secret("api_key", "YouTube API Key").required().info("Your YouTube Data API key."),
            dropdown("region", "Region", &REGIONS.iter().map(|r| r.0).collect::<Vec<_>>(), "Global").info("The region to get trending videos from."),
            dropdown("category", "Category", &CATEGORIES.iter().map(|r| r.0).collect::<Vec<_>>(), "All").info("The category of videos to retrieve."),
            InputSpec::int("max_results", "Max Results").value(json!(10)).info("Maximum number of trending videos to return (1-50)."),
            InputSpec::bool("include_statistics", "Include Statistics").value(json!(true)).info("Include video statistics (views, likes, comments)."),
            InputSpec::bool("include_content_details", "Include Content Details").value(json!(true)).advanced().info("Include video duration and quality info."),
            InputSpec::bool("include_thumbnails", "Include Thumbnails").value(json!(true)).advanced().info("Include video thumbnail URLs."),
        ],
        "trending_videos",
        "Trending Videos",
        "get_trending_videos",
    )
}

handler!(trending_run, |o, c, _out| {
    let key = yt_key(c)?;
    let region = text_or(c, "region", "Global")?;
    let category = text_or(c, "category", "All")?;
    let code = REGIONS.iter().find(|r| r.0 == region).map(|r| r.1).ok_or_else(|| ComponentError::build("Unknown region"))?;
    let cat = CATEGORIES.iter().find(|r| r.0 == category).map(|r| r.1).ok_or_else(|| ComponentError::build("Unknown category"))?;
    let (stats, details, thumb) = (bool_or(c, "include_statistics", true)?, bool_or(c, "include_content_details", true)?, bool_or(c, "include_thumbnails", true)?);
    let mut parts = vec!["snippet"];
    if stats {
        parts.push("statistics");
    }
    if details {
        parts.push("contentDetails");
    }
    let v = match yt(o, c, &key, "videos", &[("part", Some(parts.join(","))), ("chart", Some("mostPopular".into())), ("regionCode", Some(code.into())), ("maxResults", Some(int_or(c, "max_results", 10)?.clamp(1, 50).to_string())), ("videoCategoryId", Some(cat.to_owned()).filter(|c| c != "0"))]).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(yt_err_table(&e.to_string())),
    };
    let rows = v
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|i| {
            let sn = &i["snippet"];
            let mut r = Map::new();
            r.insert("video_id".into(), json!(field(i, "id")));
            for (k, s) in [("title", "title"), ("description", "description"), ("channel_id", "channelId"), ("channel_title", "channelTitle"), ("published_at", "publishedAt")] {
                r.insert(k.into(), json!(field(sn, s)));
            }
            r.insert("url".into(), json!(format!("https://www.youtube.com/watch?v={}", field(i, "id"))));
            r.insert("region".into(), json!(region));
            r.insert("category".into(), json!(category));
            if thumb {
                thumbs("thumbnail_", sn, &mut r);
            }
            if stats {
                for (k, s) in [("view_count", "viewCount"), ("like_count", "likeCount"), ("comment_count", "commentCount")] {
                    r.insert(k.into(), ytn(&i["statistics"], s));
                }
            }
            if details {
                let cd = &i["contentDetails"];
                r.insert("duration".into(), json!(format_duration(&field(cd, "duration"))));
                r.insert("definition".into(), json!(cd.get("definition").map(jstr).unwrap_or_else(|| "hd".into()).to_uppercase()));
                r.insert("has_captions".into(), json!(field(cd, "caption") == "true"));
                r.insert("licensed_content".into(), cd.get("licensedContent").cloned().unwrap_or(json!(false)));
                r.insert("projection".into(), json!(cd.get("projection").map(jstr).unwrap_or_else(|| "rectangular".into())));
            }
            Value::Object(r)
        })
        .collect();
    Ok(table_val(rows))
});

fn video_template() -> ComponentTemplate {
    yt_template(
        "YouTubeVideoDetailsComponent",
        "YouTube Video Details",
        "Retrieves detailed information and statistics about YouTube videos.",
        vec![
            InputSpec::message_text("video_url", "Video URL").required().tool_mode().info("The URL of the YouTube video."),
            InputSpec::secret("api_key", "YouTube API Key").required().info("Your YouTube Data API key."),
            InputSpec::bool("include_statistics", "Include Statistics").value(json!(true)).info("Include video statistics (views, likes, comments)."),
            InputSpec::bool("include_content_details", "Include Content Details").value(json!(true)).advanced().info("Include video duration, quality, and age restriction info."),
            InputSpec::bool("include_tags", "Include Tags").value(json!(true)).advanced().info("Include video tags and keywords."),
            InputSpec::bool("include_thumbnails", "Include Thumbnails").value(json!(true)).advanced().info("Include video thumbnail URLs in different resolutions."),
        ],
        "video_data",
        "Video Data",
        "get_video_details",
    )
}

handler!(video_run, |o, c, _out| {
    let key = yt_key(c)?;
    let vid = video_id(&need(c, "video_url", "Video URL")?);
    let (stats, details, tags, thumb) = (bool_or(c, "include_statistics", true)?, bool_or(c, "include_content_details", true)?, bool_or(c, "include_tags", true)?, bool_or(c, "include_thumbnails", true)?);
    let mut parts = vec!["snippet"];
    if stats {
        parts.push("statistics");
    }
    if details {
        parts.push("contentDetails");
    }
    let v = match yt(o, c, &key, "videos", &[("part", Some(parts.join(","))), ("id", Some(vid.clone()))]).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(yt_err_table(&e.to_string())),
    };
    let Some(info) = v.pointer("/items/0") else { return Ok(yt_err_table("Video not found")) };
    let sn = &info["snippet"];
    let mut r = Map::new();
    r.insert("video_id".into(), json!(vid));
    r.insert("url".into(), json!(format!("https://www.youtube.com/watch?v={vid}")));
    for (k, s) in [("title", "title"), ("description", "description"), ("published_at", "publishedAt"), ("channel_id", "channelId"), ("channel_title", "channelTitle")] {
        r.insert(k.into(), json!(field(sn, s)));
    }
    r.insert("category_id".into(), json!(sn.get("categoryId").map(jstr).unwrap_or_else(|| "Unknown".into())));
    r.insert("live_broadcast_content".into(), json!(sn.get("liveBroadcastContent").map(jstr).unwrap_or_else(|| "none".into())));
    if stats {
        for (k, s) in [("view_count", "viewCount"), ("like_count", "likeCount"), ("favorite_count", "favoriteCount"), ("comment_count", "commentCount")] {
            r.insert(k.into(), ytn(&info["statistics"], s));
        }
    }
    if details {
        let cd = &info["contentDetails"];
        r.insert("duration".into(), json!(format_duration(&field(cd, "duration"))));
        r.insert("dimension".into(), json!(cd.get("dimension").map(jstr).unwrap_or_else(|| "2d".into())));
        r.insert("definition".into(), json!(cd.get("definition").map(jstr).unwrap_or_else(|| "hd".into()).to_uppercase()));
        r.insert("has_captions".into(), json!(field(cd, "caption") == "true"));
        r.insert("licensed_content".into(), cd.get("licensedContent").cloned().unwrap_or(json!(false)));
        r.insert("projection".into(), json!(cd.get("projection").map(jstr).unwrap_or_else(|| "rectangular".into())));
        r.insert("has_custom_thumbnails".into(), cd.get("hasCustomThumbnail").cloned().unwrap_or(json!(false)));
    }
    if tags {
        let t = sn.get("tags").and_then(Value::as_array).cloned().unwrap_or_default();
        r.insert("tags_count".into(), json!(t.len()));
        r.insert("tags".into(), json!(t.iter().map(jstr).collect::<Vec<_>>().join(", ")));
    }
    if thumb {
        thumbs("thumbnail_", sn, &mut r);
    }
    Ok(table_val(vec![Value::Object(r)]))
});

/// Register the miscellaneous components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, ha_control_template(), ha_control_run))
        .register(Def::new(o, ha_states_template(), ha_states_run))
        .register(Def::new(o, plivo_lookup_template(), plivo_lookup_run))
        .register(Def::new(o, plivo_call_template(), plivo_call_run))
        .register(Def::new(o, plivo_sms_template(), plivo_sms_run))
        .register(Def::new(o, olivya_template(), olivya_run))
        .register(Def::new(o, icosa_template(), icosa_run))
        .register(Def::new(o, langwatch_template(), langwatch_run))
        .register(Def::new(o, channel_template(), channel_run))
        .register(Def::new(o, comments_template(), comments_run))
        .register(Def::new(o, yt_search_template(), yt_search_run))
        .register(Def::new(o, trending_template(), trending_run))
        .register(Def::new(o, video_template(), video_run));
    let _ = rows_of;
}
