//! Inputs and outputs: `ChatInput`, `TextInput`, `ChatOutput`, `TextOutput`.

use async_trait::async_trait;
use weftra_core::value::{LfMessage, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

fn common_chat_inputs(sender_default: &str, name_default: &str) -> Vec<InputSpec> {
    let mut sender = dropdown("sender", "Sender Type", &[SENDER_AI, SENDER_USER], sender_default);
    sender.advanced = true;
    vec![
        InputSpec::bool("should_store_message", "Store Messages").value(json!(true)).advanced().info("Store the message in the history."),
        sender,
        InputSpec::message_text("sender_name", "Sender Name").value(json!(name_default)).advanced().info("Name of the sender."),
        InputSpec::message_text("session_id", "Session ID").advanced().info("The session ID of the chat. If empty, the current session ID parameter will be used."),
        InputSpec::message_text("context_id", "Context ID").value(json!("")).advanced().info("The context ID of the chat."),
    ]
}

/// `ChatInput`: the chat entry point of a flow.
pub struct ChatInput {
    opts: BuiltinOptions,
}

impl ChatInput {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for ChatInput {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("ChatInput", "Chat Input", "input_output")
            .description("Get chat inputs from the Playground.")
            .icon("MessagesSquare")
            .input(InputSpec::multiline("input_value", "Input Text").value(json!("")).info("Message to be passed as input."));
        for i in common_chat_inputs(SENDER_USER, SENDER_NAME_USER) {
            t = t.input(i);
        }
        t = t.input(InputSpec::file("files", "Files", &["csv", "json", "pdf", "txt", "md", "mdx", "yaml", "yml", "xml", "html", "htm", "docx", "py", "sh", "sql", "js", "ts", "tsx", "jpg", "jpeg", "png", "bmp", "image"]).list().advanced().info("Files to be sent with the message."));
        t.documentation = "https://docs.langflow.org/chat-input-and-output".into();
        t.output(OutputDef::new("message", "Chat Message", &["Message"]).method("message_response"))
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mut msg = LfMessage::new(ctx.text("input_value")?);
        let sender = opt(ctx, "sender")?.unwrap_or_else(|| SENDER_USER.to_owned());
        let default_name = if sender == SENDER_AI { SENDER_NAME_AI } else { SENDER_NAME_USER };
        msg.sender = Some(sender);
        msg.sender_name = Some(opt(ctx, "sender_name")?.unwrap_or_else(|| default_name.to_owned()));
        msg.session_id = Some(opt(ctx, "session_id")?.unwrap_or_else(|| ctx.session_id.clone())).filter(|s| !s.is_empty());
        msg.context_id = opt(ctx, "context_id")?;
        // attachments: the field's paths plus the run's files (v1 per-flow paths, v2 file ids); ids and
        // stored paths resolve through the host file store when there is one
        let mut refs: Vec<String> = match ctx.input("files") {
            Some(v) => v.items().iter().filter_map(|f| f.to_text().ok()).filter(|s| !s.is_empty()).collect(),
            None => vec![],
        };
        for f in ctx.files() {
            if !f.is_empty() && !refs.contains(f) {
                refs.push(f.clone());
            }
        }
        let mut files = Vec::with_capacity(refs.len());
        for r in refs {
            let resolved = match &self.opts.file_store {
                Some(store) => store.resolve(ctx.user_id(), &r).await.map(|p| p.to_string_lossy().into_owned()).unwrap_or(r),
                None => r,
            };
            files.push(Value::String(resolved));
        }
        msg.files = files;
        let store = bool_or(ctx, "should_store_message", true)?;
        let sent = publish(ctx, &self.opts, msg, store).await?;
        ctx.set_status(json!(sent.text));
        Ok(FlowValue::Message(sent))
    }
}

/// `TextInput`: a plain text entry.
pub struct TextInput;

#[async_trait]
impl Component for TextInput {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("TextInput", "Text Input", "input_output")
            .description("Get user text inputs.")
            .icon("type")
            .input(InputSpec::multiline("input_value", "Text").info("Text to be passed as input."))
            .output(OutputDef::new("text", "Output Text", &["Message"]).method("text_response"))
    }
    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(message_value(ctx.text("input_value")?))
    }
}

/// `TextOutput`: shows text in the playground.
pub struct TextOutput;

#[async_trait]
impl Component for TextOutput {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("TextOutput", "Text Output", "input_output")
            .description("Sends text output via API.")
            .icon("type")
            .input(InputSpec::multiline("input_value", "Inputs").info("Text to be passed as output."))
            .output(OutputDef::new("text", "Output Text", &["Message"]).method("text_response"))
    }
    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let text = ctx.text("input_value")?;
        ctx.set_status(json!(text));
        Ok(message_value(text))
    }
}

/// `ChatOutput`: sends the flow result to the chat.
pub struct ChatOutput {
    opts: BuiltinOptions,
}

impl ChatOutput {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

/// Render a table as a markdown table.
pub(crate) fn table_to_markdown(t: &Table, clean: bool) -> String {
    let cols = &t.columns;
    if cols.is_empty() {
        return String::new();
    }
    let cell = |v: Option<&Value>| {
        let s = v.map(json_to_string).unwrap_or_default();
        let s = if clean { s.replace(['\n', '\r'], " ").trim().to_owned() } else { s.replace('\n', "<br>") };
        s.replace('|', "\\|")
    };
    let mut out = format!("| {} |\n| {} |\n", cols.join(" | "), cols.iter().map(|_| "---").collect::<Vec<_>>().join(" | "));
    for r in &t.rows {
        if clean && r.values().all(|v| json_to_string(v).trim().is_empty()) {
            continue;
        }
        out.push_str(&format!("| {} |\n", cols.iter().map(|c| cell(r.get(c))).collect::<Vec<_>>().join(" | ")));
    }
    out.trim_end().to_owned()
}

/// Convert a chat output payload into message text.
pub(crate) fn render_output(v: &FlowValue, data_template: &str, clean: bool) -> Result<String, ComponentError> {
    Ok(match v {
        FlowValue::Message(m) => m.text.clone(),
        FlowValue::Data(d) => {
            let text = format_data(data_template, d);
            if text.trim().is_empty() && !d.data.is_empty() {
                // a Data without the template's key (a structured agent response, say) is shown as its JSON, like Langflow's `safe_convert`
                format!("```json\n{}\n```", serde_json::to_string_pretty(&d.data).map_err(|e| ComponentError::build(e.to_string()))?)
            } else {
                text
            }
        }
        FlowValue::Table(t) => table_to_markdown(t, clean),
        FlowValue::List(l) => l.iter().map(|x| render_output(x, data_template, clean)).collect::<Result<Vec<_>, _>>()?.join("\n"),
        other => other.to_text()?,
    })
}

/// Whether `m` is the message a `ChatInput` announced. Langflow asks the graph whether ChatOutput's neighbour
/// is a ChatInput; here the message's provenance answers: the stamp sets `component_id` to the announcing
/// vertex (`ChatInput-xxxx`), and a ChatInput leaves its own vertex as `properties.source`.
fn is_chat_input_message(m: &LfMessage) -> bool {
    let Some(component) = m.component_id.as_deref() else { return false };
    if component.split('-').next() == Some("ChatInput") {
        return true;
    }
    let source = m.properties.get("source");
    let field = |k: &str| source.and_then(|s| s.get(k)).and_then(Value::as_str);
    field("source") == Some("ChatInput") && field("id") == Some(component)
}

#[async_trait]
impl Component for ChatOutput {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("ChatOutput", "Chat Output", "input_output")
            .description("Display a chat message in the Playground.")
            .icon("MessagesSquare")
            .input(InputSpec::handle("input_value", "Inputs", &["Data", "JSON", "DataFrame", "Table", "Message"]).required().info("Message to be passed as output."));
        for i in common_chat_inputs(SENDER_AI, SENDER_NAME_AI) {
            t = t.input(i);
        }
        t = t
            .input(InputSpec::message_text("data_template", "Data Template").value(json!("{text}")).advanced().info("Template to convert Data to Text."))
            .input(InputSpec::bool("clean_data", "Basic Clean Data").value(json!(true)).advanced().info("Whether to clean data before converting to string."));
        t.documentation = "https://docs.langflow.org/chat-input-and-output".into();
        t.output(OutputDef::new("message", "Output Message", &["Message"]).method("message_response"))
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let input = ctx.require("input_value")?;
        let template = opt(ctx, "data_template")?.unwrap_or_else(|| "{text}".to_owned());
        let text = render_output(input, &template, bool_or(ctx, "clean_data", true)?)?;
        // A message that was already announced (streamed by a model) keeps its id, so consumers see an update.
        // The user's own message (from a ChatInput) is not reused: the reply is a new message with its own id,
        // as Langflow's ChatOutput does when it is connected to a ChatInput.
        let mut msg = match input {
            FlowValue::Message(m) if !is_chat_input_message(m) => m.clone(),
            _ => LfMessage::new(""),
        };
        msg.text = text;
        let sender = opt(ctx, "sender")?.unwrap_or_else(|| SENDER_AI.to_owned());
        let default_name = if sender == SENDER_USER { SENDER_NAME_USER } else { SENDER_NAME_AI };
        msg.sender = Some(sender);
        msg.sender_name = Some(opt(ctx, "sender_name")?.unwrap_or_else(|| default_name.to_owned()));
        if let Some(s) = opt(ctx, "session_id")? {
            msg.session_id = Some(s);
        } else if msg.session_id.is_none() && !ctx.session_id.is_empty() {
            msg.session_id = Some(ctx.session_id.clone());
        }
        if let Some(c) = opt(ctx, "context_id")? {
            msg.context_id = Some(c);
        }
        let sent = publish(ctx, &self.opts, msg, bool_or(ctx, "should_store_message", true)?).await?;
        ctx.set_status(json!(sent.text));
        Ok(FlowValue::Message(sent))
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    #[test]
    fn data_without_the_template_key_is_shown_as_json() {
        let mut m = serde_json::Map::new();
        m.insert("retailer".into(), json!("Shop"));
        let d = FlowValue::Data(weftra_core::value::Data::from_map(m));
        let text = render_output(&d, "{text}", true).unwrap();
        assert!(text.starts_with("```json") && text.contains("\"retailer\": \"Shop\""), "{text}");
        // a Data that has the key keeps the template rendering
        let t = FlowValue::Data(weftra_core::value::Data::from_text("hello"));
        assert_eq!(render_output(&t, "{text}", true).unwrap(), "hello");
    }
}
