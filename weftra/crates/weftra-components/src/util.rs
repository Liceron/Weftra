//! Small helpers shared by the components.

use std::sync::Arc;

use nexura_core::{ExecutionContext, NexuraError};
use weftra_core::value::{Data, LfMessage, Memory};
use weftra_core::{ComponentContext, ComponentError, FlowValue, InputSpec};
use serde_json::{json, Value};

use crate::options::BuiltinOptions;

/// Sender value of user messages.
pub const SENDER_USER: &str = "User";
/// Sender value of machine messages.
pub const SENDER_AI: &str = "Machine";
/// Default display name of the user.
pub const SENDER_NAME_USER: &str = "User";
/// Default display name of the machine.
pub const SENDER_NAME_AI: &str = "AI";

/// Convert any displayable error into a build error.
pub(crate) fn err(e: impl std::fmt::Display) -> ComponentError {
    ComponentError::build(e.to_string())
}

/// Convert a core error (provider errors are already redacted by the provider crates).
pub(crate) fn nx(e: NexuraError) -> ComponentError {
    match e {
        NexuraError::Cancelled => ComponentError::Cancelled,
        other => ComponentError::build(other.to_string()),
    }
}

/// Text of an input; `None` when absent or blank after trimming.
pub(crate) fn opt(ctx: &ComponentContext, name: &str) -> Result<Option<String>, ComponentError> {
    Ok(ctx.text_opt(name)?.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
}

/// Text of an input (raw, not trimmed); the default when absent.
pub(crate) fn text_or(ctx: &ComponentContext, name: &str, default: &str) -> Result<String, ComponentError> {
    Ok(ctx.text_opt(name)?.unwrap_or_else(|| default.to_owned()))
}

/// Integer input with a default (blank counts as unset).
pub(crate) fn int_or(ctx: &ComponentContext, name: &str, default: i64) -> Result<i64, ComponentError> {
    if opt(ctx, name)?.is_none() {
        return Ok(default);
    }
    ctx.int_or(name, default)
}

/// Optional integer input (blank counts as unset).
pub(crate) fn int_opt(ctx: &ComponentContext, name: &str) -> Result<Option<i64>, ComponentError> {
    if opt(ctx, name)?.is_none() {
        return Ok(None);
    }
    ctx.int_or(name, 0).map(Some)
}

/// Optional float input (blank counts as unset).
pub(crate) fn float_opt(ctx: &ComponentContext, name: &str) -> Result<Option<f64>, ComponentError> {
    if opt(ctx, name)?.is_none() {
        return Ok(None);
    }
    ctx.float_or(name, 0.0).map(Some)
}

/// Boolean input with a default.
pub(crate) fn bool_or(ctx: &ComponentContext, name: &str, default: bool) -> Result<bool, ComponentError> {
    if opt(ctx, name)?.is_none() {
        return Ok(default);
    }
    ctx.bool_or(name, default)
}

/// Secret input: a secret value, or non-blank plain text.
pub(crate) fn secret_opt(ctx: &ComponentContext, name: &str) -> Option<String> {
    ctx.secret(name).map(|s| s.expose().trim().to_owned()).filter(|s| !s.is_empty())
}

/// A plain machine message value.
pub(crate) fn ai_message(text: impl Into<String>) -> LfMessage {
    LfMessage::new(text).with_sender(SENDER_AI, SENDER_NAME_AI)
}

/// Wrap text into a `Message` value.
pub(crate) fn message_value(text: impl Into<String>) -> FlowValue {
    FlowValue::Message(LfMessage::new(text))
}

/// Execution context for nexura-core calls made on behalf of a vertex (cancellation, run and node ids).
pub(crate) fn exec_ctx(ctx: &ComponentContext) -> ExecutionContext {
    let mut e = ExecutionContext::new().with_run_id(ctx.run_id.clone());
    e.cancel = ctx.cancel_token();
    e.node_id = Some(ctx.vertex_id.clone());
    e
}

/// Flatten any value into `Data` items: tables give one per row, lists are flattened, `Null` gives none.
pub(crate) fn data_items(v: &FlowValue) -> Result<Vec<Data>, ComponentError> {
    match v {
        FlowValue::Null => Ok(vec![]),
        FlowValue::Table(t) => Ok(t.to_data_list()),
        FlowValue::List(l) => {
            let mut out = Vec::new();
            for x in l {
                out.extend(data_items(x)?);
            }
            Ok(out)
        }
        FlowValue::Json(Value::Array(a)) => Ok(a
            .iter()
            .map(|x| match x {
                Value::Object(o) => Data::from_map(o.clone()),
                other => Data::from_text(match other {
                    Value::String(s) => s.clone(),
                    o => o.to_string(),
                }),
            })
            .collect()),
        other => Ok(vec![other.to_data()?]),
    }
}

/// The items of a list-like input (empty when absent).
pub(crate) fn input_data_items(ctx: &ComponentContext, name: &str) -> Result<Vec<Data>, ComponentError> {
    match ctx.input(name) {
        // an empty text input (an unset field) is no data, like an empty value in Langflow
        Some(FlowValue::Text(s)) if s.trim().is_empty() => Ok(vec![]),
        Some(v) => data_items(v),
        None => Ok(vec![]),
    }
}

/// Render a JSON value the way Langflow stringifies data values (strings raw, everything else JSON).
pub(crate) fn json_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Replace `{key}` placeholders using `lookup`. Unknown identifier-like keys become empty (Langflow's default-dict
/// behaviour); text that is not a plain key (JSON braces, spaces, quotes) is left untouched.
pub(crate) fn fill_placeholders(template: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '{' {
            if let Some(end) = chars[i + 1..].iter().position(|&x| x == '}') {
                let key: String = chars[i + 1..i + 1 + end].iter().collect();
                let simple = !key.is_empty() && key.chars().all(|k| k.is_alphanumeric() || matches!(k, '_' | '-' | '.'));
                if simple {
                    out.push_str(&lookup(&key).unwrap_or_default());
                    i += end + 2;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Format `data` with a Langflow-style template: `{text}` and any other key of the data.
pub(crate) fn format_data(template: &str, data: &Data) -> String {
    fill_placeholders(template, &|k| {
        if k == "text" {
            return Some(data.get_text());
        }
        data.data.get(k).map(json_to_string)
    })
}

/// Store a message in the chat memory (errors are reported, not swallowed).
pub(crate) async fn remember(opts: &BuiltinOptions, session: &str, msg: &LfMessage) -> Result<(), ComponentError> {
    let mem: &Arc<dyn Memory> = &opts.memory;
    mem.add(session, msg.clone()).await
}

/// Announce a message and persist it in the chat memory. Returns the stamped message.
pub(crate) async fn publish(ctx: &ComponentContext, opts: &BuiltinOptions, msg: LfMessage, store: bool) -> Result<LfMessage, ComponentError> {
    let sent = ctx.send_message(msg);
    if store {
        let session = sent.session_id.clone().unwrap_or_else(|| ctx.session_id.clone());
        remember(opts, &session, &sent).await?;
    }
    Ok(sent)
}

/// The stored model name of a `model` / `model_name` component (empty when none).
pub(crate) fn stored_model_name(ctx: &ComponentContext) -> String {
    if let Ok(Some(m)) = opt(ctx, "model_name") {
        return m;
    }
    let v = match ctx.input("model") {
        Some(FlowValue::Json(v)) => v.clone(),
        Some(FlowValue::List(l)) => l.first().map(FlowValue::to_json_value).unwrap_or(Value::Null),
        Some(FlowValue::Text(s)) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone())),
        _ => Value::Null,
    };
    crate::models::parse_model_value(&v).1.unwrap_or_default()
}

/// The language model of a component that has the `model` ModelInput (Agent, slice (a) components): a
/// connected `LanguageModel` handle wins; otherwise the model override in force (spec 10, 1.3), then the
/// stored provider / model / api key.
pub(crate) fn language_model(ctx: &ComponentContext, opts: &BuiltinOptions) -> Result<Arc<dyn nexura_core::ChatModel>, ComponentError> {
    if let Some(FlowValue::Model(m)) = ctx.input("model") {
        return Ok(m.clone());
    }
    if let Some(r) = opts.override_chat_model(ctx, &stored_model_name(ctx)) {
        return r;
    }
    crate::models::resolve_language_model(ctx, opts)
}

/// Dropdown input with a default value.
pub(crate) fn dropdown(name: &str, display: &str, options: &[&str], default: &str) -> InputSpec {
    InputSpec::dropdown(name, display, options).value(json!(default))
}

