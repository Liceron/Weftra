//! Slack action components over the Slack Web API: `chat.postMessage`, `reactions.add`, `canvases.create`,
//! `conversations.members`, `users.info`, `conversations.replies` and `search.messages`. The `connection` field names a
//! variable holding the Slack token (spec 10, 2.15): bot actions need a bot token (`xoxb-`), user actions a user token
//! (`xoxp-`); an app-level token (`xapp-`) is refused.
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! No Slack documentation page was opened; method names follow the Langflow components' `slack_sdk` calls.

use std::time::Duration;

use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::kit::*;
use crate::options::BuiltinOptions;
use crate::util::*;

#[derive(Clone, Copy, PartialEq)]
enum Identity {
    Bot,
    User,
}

impl Identity {
    fn label(self) -> &'static str {
        match self {
            Identity::Bot => "bot",
            Identity::User => "user",
        }
    }
}

fn token_for(c: &ComponentContext, want: Identity) -> Result<String, ComponentError> {
    let t = need_secret(c, "connection", "Slack connection")?;
    if t.starts_with("xapp-") {
        return Err(ComponentError::build(format!("This Slack connection holds an app-level token (xapp-), which only opens Socket Mode connections; this action requires a {} token.", want.label())));
    }
    let actual = if t.starts_with("xoxb-") {
        Identity::Bot
    } else if t.starts_with("xoxp-") || t.starts_with("xoxe.xoxp-") {
        Identity::User
    } else {
        return Err(ComponentError::build(format!("The type of this Slack connection's token could not be verified; this action requires a {} token.", want.label())));
    };
    if actual != want {
        return Err(ComponentError::build(format!("This Slack connection holds a {} token; this action requires a {} token.", actual.label(), want.label())));
    }
    Ok(t)
}

/// One Web API call. `post` sends a JSON body; otherwise the parameters go in the query string. `ok: false` becomes
/// an error naming Slack's error code.
async fn slack(o: &BuiltinOptions, c: &ComponentContext, token: &str, method: &str, params: Value, post: bool) -> Result<Value, ComponentError> {
    let base = format!("https://slack.com/api/{method}");
    let req = if post {
        json_req(Method::Post, base, &params).header("Content-Type", "application/json; charset=utf-8")
    } else {
        let pairs: Vec<(String, Option<String>)> = params.as_object().map(|m| m.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), Some(jstr(v)))).collect()).unwrap_or_default();
        let refs: Vec<(&str, Option<String>)> = pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        HttpRequest::get(with_query(&base, &refs))
    };
    let v = json_call(o, c, req.bearer(token).timeout(Some(Duration::from_secs(30))), "Slack", &[token]).await?;
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(ComponentError::build(format!("Slack {method} failed: {}", scrub(&field(&v, "error"), &[token]))));
    }
    Ok(v)
}

fn str_in(name: &str, display: &str, info: &str) -> InputSpec {
    InputSpec::str(name, display).info(info)
}

fn base(name: &str, display: &str, desc: &str) -> ComponentTemplate {
    tpl(name, display, "slack", "Slack", desc).input(connection("Connection"))
}

/// Blocks / attachments: Data (or JSON object) items.
fn dicts(c: &ComponentContext, name: &str) -> Result<Option<Vec<Value>>, ComponentError> {
    let items = match c.input(name) {
        None | Some(FlowValue::Null) => return Ok(None),
        Some(FlowValue::List(l)) => l.iter().map(FlowValue::to_json_value).collect::<Vec<_>>(),
        Some(FlowValue::Data(d)) => vec![Value::Object(d.data.clone())],
        Some(FlowValue::Json(Value::Array(a))) => a.clone(),
        Some(FlowValue::Text(s)) if s.trim().is_empty() => return Ok(None),
        Some(other) => vec![other.to_json_value()],
    };
    let mut out = Vec::new();
    for i in items {
        match i {
            Value::Null => {}
            Value::Object(m) if m.is_empty() => {}
            Value::Object(_) => out.push(i),
            Value::String(s) if s.is_empty() => {}
            _ => return Err(ComponentError::build("Slack blocks and attachments must be Data or dict objects.")),
        }
    }
    Ok(if out.is_empty() { None } else { Some(out) })
}

fn post_payload(c: &ComponentContext, broadcast: bool, attachments: bool) -> Result<Value, ComponentError> {
    let channel = opt(c, "channel")?.ok_or_else(|| ComponentError::build("Channel is required."))?;
    let text = text_or(c, "text", "")?;
    if text.is_empty() {
        return Err(ComponentError::build("Message text is required."));
    }
    if text.chars().count() > 40_000 {
        return Err(ComponentError::build(format!("Message text is {} characters; Slack truncates above 40000.", text.chars().count())));
    }
    let mut p = Map::new();
    p.insert("channel".into(), json!(channel));
    p.insert("text".into(), json!(text));
    if let Some(t) = opt(c, "thread_ts")? {
        p.insert("thread_ts".into(), json!(t));
    }
    if broadcast && bool_or(c, "reply_broadcast", false)? {
        p.insert("reply_broadcast".into(), json!(true));
    }
    if let Some(b) = dicts(c, "blocks")? {
        p.insert("blocks".into(), json!(b));
    }
    if attachments {
        if let Some(a) = dicts(c, "attachments")? {
            p.insert("attachments".into(), json!(a));
        }
    }
    if opt(c, "unfurl_links")?.is_some() {
        p.insert("unfurl_links".into(), json!(bool_or(c, "unfurl_links", true)?));
    }
    Ok(Value::Object(p))
}

fn message_result(v: &Value) -> FlowValue {
    data_val(json!({"channel": v.get("channel").cloned().unwrap_or(Value::Null), "ts": v.get("ts").cloned().unwrap_or(Value::Null), "message": v.get("message").cloned().unwrap_or(json!({}))}))
}

fn post_template(name: &str, display: &str, desc: &str, app: bool) -> ComponentTemplate {
    let mut t = base(name, display, desc)
        .input(str_in("channel", "Channel", if app { "Conversation ID or channel name the bot has been added to." } else { "Conversation ID or channel name the connected user can post to." }).required())
        .input(InputSpec::multiline("text", "Text").required().info("Message body. Slack truncates above 40,000 characters."))
        .input(str_in("thread_ts", "Thread timestamp", "Reply inside this thread instead of posting to the channel.").advanced());
    if app {
        t = t.input(InputSpec::bool("reply_broadcast", "Also send to channel").value(json!(false)).info("Broadcast a threaded reply back to the channel.").advanced());
    }
    t = t.input(InputSpec::data("blocks", "Blocks").list().info("Optional Block Kit blocks, as Data objects.").advanced());
    if app {
        t = t.input(InputSpec::data("attachments", "Attachments").list().info("Optional legacy attachments, as Data objects.").advanced());
    }
    t.input(InputSpec::bool("unfurl_links", "Unfurl links").value(json!(true)).advanced()).output(OutputDef::new("message", "Message", DATA).method("build_message"))
}

handler!(post_app_run, |o, c, _out| {
    let t = token_for(c, Identity::Bot)?;
    let p = post_payload(c, true, true)?;
    Ok(message_result(&slack(o, c, &t, "chat.postMessage", p, true).await?))
});

handler!(send_user_run, |o, c, _out| {
    let t = token_for(c, Identity::User)?;
    let p = post_payload(c, false, false)?;
    Ok(message_result(&slack(o, c, &t, "chat.postMessage", p, true).await?))
});

fn reaction_template() -> ComponentTemplate {
    base("SlackAddReaction", "Slack: Add Reaction (as app)", "Add an emoji reaction to a Slack message as the app's bot user.")
        .input(str_in("channel", "Channel ID", "Conversation ID holding the message, for example C0SLACKDEMO.").required())
        .input(str_in("timestamp", "Message timestamp", "Timestamp of the message to react to, for example 1700000000.000100.").required())
        .input(str_in("emoji_name", "Emoji name", "Emoji name without colons, for example 'thumbsup'.").required())
        .output(OutputDef::new("result", "Result", DATA).method("build_result"))
}

handler!(reaction_run, |o, c, _out| {
    let t = token_for(c, Identity::Bot)?;
    let channel = need(c, "channel", "Channel ID")?;
    let ts = need(c, "timestamp", "Message timestamp")?;
    let emoji = need(c, "emoji_name", "Emoji name")?.trim_matches(':').to_owned();
    if emoji.is_empty() {
        return Err(ComponentError::build("Emoji name is required."));
    }
    let v = slack(o, c, &t, "reactions.add", json!({"channel": channel, "timestamp": ts, "name": emoji}), true).await?;
    Ok(data_val(json!({"ok": v.get("ok").and_then(Value::as_bool).unwrap_or(false), "channel": channel, "timestamp": ts, "name": emoji})))
});

fn canvas_template() -> ComponentTemplate {
    base("SlackCanvas", "Slack: Create Canvas (as user)", "Create a Slack canvas owned by the connected user from markdown.")
        .input(str_in("title", "Title", "Optional canvas title."))
        .input(InputSpec::multiline("markdown", "Markdown").required().info("Canvas body as markdown. Slack accepts up to 1 MiB."))
        .input(str_in("channel_id", "Channel ID", "Adds the canvas as a channel tab. Required on free Slack plans.").advanced())
        .output(OutputDef::new("canvas", "Canvas", DATA).method("build_canvas"))
}

handler!(canvas_run, |o, c, _out| {
    let t = token_for(c, Identity::User)?;
    let md = text_or(c, "markdown", "")?;
    if md.is_empty() {
        return Err(ComponentError::build("Markdown is required."));
    }
    if md.len() > 1024 * 1024 {
        return Err(ComponentError::build(format!("Canvas markdown is {} bytes; Slack accepts up to 1048576.", md.len())));
    }
    let mut req = json!({"document_content": {"type": "markdown", "markdown": md}});
    let title = opt(c, "title")?;
    let channel = opt(c, "channel_id")?;
    if let Some(t) = &title {
        req["title"] = json!(t);
    }
    if let Some(ch) = &channel {
        req["channel_id"] = json!(ch);
    }
    let v = slack(o, c, &t, "canvases.create", req, true).await?;
    c.set_status(json!(format!("Created canvas {}", field(&v, "canvas_id"))));
    Ok(data_val(json!({"canvas_id": v.get("canvas_id").cloned().unwrap_or(Value::Null), "channel_id": channel, "title": title})))
});

fn next_cursor(v: &Value) -> Value {
    v.pointer("/response_metadata/next_cursor").and_then(Value::as_str).filter(|s| !s.is_empty()).map(Value::from).unwrap_or(Value::Null)
}

fn pos_limit(c: &ComponentContext, label: &str) -> Result<Option<i64>, ComponentError> {
    match int_opt(c, "limit")?.filter(|n| *n != 0) {
        Some(n) if n < 1 => Err(ComponentError::build(format!("{label} must be positive; got {n}."))),
        other => Ok(other),
    }
}

fn members_template() -> ComponentTemplate {
    base("SlackListChannelMembers", "Slack: List Channel Members (as app)", "List the members of a Slack conversation the app's bot user can see.")
        .input(str_in("channel", "Channel ID", "Conversation ID, for example C0SLACKDEMO.").required())
        .input(InputSpec::bool("channel_is_private", "Private channel").value(json!(false)).info("Requests the groups:read scope. The bot must be a member of the private channel."))
        .input(InputSpec::bool("resolve_names", "Resolve display names").value(json!(false)).info("Calls users.info for each member, which requires the users:read scope."))
        .input(InputSpec::int("limit", "Members per page").value(json!(200)).advanced())
        .input(str_in("cursor", "Cursor", "Cursor from a previous run's Pagination output. Leave empty for the first page.").advanced())
        .output(OutputDef::new("members", "Members", DATA).method("build_members"))
        .output(OutputDef::new("pagination", "Pagination", DATA).method("build_pagination"))
}

handler!(members_run, |o, c, out| {
    let t = token_for(c, Identity::Bot)?;
    let channel = need(c, "channel", "Channel ID")?;
    let limit = pos_limit(c, "Members per page")?;
    let v = slack(o, c, &t, "conversations.members", json!({"channel": channel, "limit": limit, "cursor": opt(c, "cursor")?}), false).await?;
    if out == "pagination" {
        return Ok(data_val(json!({"next_cursor": next_cursor(&v)})));
    }
    let ids: Vec<String> = v.get("members").and_then(Value::as_array).map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    if !bool_or(c, "resolve_names", false)? {
        return Ok(data_list(ids.into_iter().map(|id| Data::from_map(obj(json!({"id": id})))).collect()));
    }
    let mut members = Vec::new();
    for id in ids {
        let info = slack(o, c, &t, "users.info", json!({"user": id}), false).await?;
        let u = info.get("user").cloned().unwrap_or(json!({}));
        let p = u.get("profile").cloned().unwrap_or(json!({}));
        let real = u.get("real_name").filter(|v| !v.is_null() && v.as_str() != Some("")).or_else(|| p.get("real_name")).cloned().unwrap_or(Value::Null);
        members.push(Data::from_map(obj(json!({"id": u.get("id").cloned().unwrap_or(json!(id)), "name": u.get("name").cloned().unwrap_or(Value::Null), "real_name": real, "display_name": p.get("display_name").cloned().unwrap_or(Value::Null), "is_bot": u.get("is_bot").cloned().unwrap_or(Value::Null)}))));
    }
    Ok(data_list(members))
});

fn thread_template() -> ComponentTemplate {
    base("SlackReadThread", "Slack: Read Thread (as user)", "Read the replies of one Slack thread the connected user can see.")
        .input(str_in("channel", "Channel ID", "Conversation ID, for example C0SLACKDEMO.").required())
        .input(str_in("ts", "Thread timestamp", "Timestamp of the thread's parent message, for example 1700000000.000100.").required())
        .input(InputSpec::int("limit", "Replies per page").value(json!(100)).advanced().info("Slack caps this at 15 for commercially distributed apps that are not listed in the Slack Marketplace."))
        .input(str_in("cursor", "Cursor", "Cursor from a previous run's Pagination output. Leave empty for the first page.").advanced())
        .input(str_in("oldest", "Oldest", "Only replies at or after this timestamp.").advanced())
        .input(str_in("latest", "Latest", "Only replies at or before this timestamp.").advanced())
        .output(OutputDef::new("messages", "Messages", DATA).method("build_messages"))
        .output(OutputDef::new("pagination", "Pagination", DATA).method("build_pagination"))
}

handler!(thread_run, |o, c, out| {
    let t = token_for(c, Identity::User)?;
    let channel = need(c, "channel", "Channel ID")?;
    let ts = need(c, "ts", "Thread timestamp")?;
    let limit = pos_limit(c, "Replies per page")?;
    let v = slack(o, c, &t, "conversations.replies", json!({"channel": channel, "ts": ts, "limit": limit, "cursor": opt(c, "cursor")?, "oldest": opt(c, "oldest")?, "latest": opt(c, "latest")?}), false).await?;
    if out == "pagination" {
        return Ok(data_val(json!({"has_more": v.get("has_more").and_then(Value::as_bool).unwrap_or(false), "next_cursor": next_cursor(&v)})));
    }
    Ok(data_list(v.get("messages").and_then(Value::as_array).map(|a| a.iter().filter_map(|m| m.as_object().cloned().map(Data::from_map)).collect()).unwrap_or_default()))
});

fn search_template() -> ComponentTemplate {
    base("SlackSearch", "Slack: Search (as user)", "Search Slack messages with the connected user's visibility.")
        .input(InputSpec::message_text("query", "Query").required().info("Slack search query, using the same modifiers as the Slack search bar (for example 'in:#general')."))
        .input(InputSpec::int("count", "Results per page").value(json!(20)).advanced().info("Between 1 and 100."))
        .input(dropdown("sort", "Sort by", &["score", "timestamp"], "score").advanced())
        .input(dropdown("sort_dir", "Sort direction", &["desc", "asc"], "desc").advanced())
        .input(str_in("cursor", "Cursor", "Cursor from a previous run's Pagination output. Leave empty for the first page.").advanced())
        .output(OutputDef::new("matches", "Matches", DATA).method("build_matches"))
        .output(OutputDef::new("pagination", "Pagination", DATA).method("build_pagination"))
}

handler!(search_run, |o, c, out| {
    let t = token_for(c, Identity::User)?;
    let q = need(c, "query", "Query")?;
    let count = int_or(c, "count", 20)?;
    if !(1..=100).contains(&count) {
        return Err(ComponentError::build(format!("Results per page must be between 1 and 100; got {count}.")));
    }
    let v = slack(o, c, &t, "search.messages", json!({"query": q, "count": count, "sort": text_or(c, "sort", "score")?, "sort_dir": text_or(c, "sort_dir", "desc")?, "cursor": opt(c, "cursor")?.unwrap_or_else(|| "*".into())}), false).await?;
    let msgs = v.get("messages").cloned().unwrap_or(Value::Null);
    if out == "pagination" {
        let mut p = obj(msgs.get("pagination").cloned().unwrap_or(json!({})));
        p.insert("next_cursor".into(), next_cursor(&v));
        return Ok(FlowValue::Data(Data::from_map(p)));
    }
    Ok(data_list(msgs.get("matches").and_then(Value::as_array).map(|a| a.iter().filter_map(|m| m.as_object().cloned().map(Data::from_map)).collect()).unwrap_or_default()))
});

/// Register the Slack components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, post_template("SlackPostAsApp", "Slack: Post Message (as app)", "Post a Slack message attributed to the app's bot user.", true), post_app_run))
        .register(Def::new(o, post_template("SlackSendAsUser", "Slack: Send Message (as user)", "Post a Slack message attributed to the connected user.", false), send_user_run))
        .register(Def::new(o, reaction_template(), reaction_run))
        .register(Def::new(o, canvas_template(), canvas_run))
        .register(Def::new(o, members_template(), members_run))
        .register(Def::new(o, thread_template(), thread_run))
        .register(Def::new(o, search_template(), search_run));
}
