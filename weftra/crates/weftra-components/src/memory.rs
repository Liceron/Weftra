//! Chat memory: an in-memory [`Memory`] implementation.

use std::collections::HashMap;

use async_trait::async_trait;
use weftra_core::value::{LfMessage, Memory};
use weftra_core::ComponentError;
use parking_lot::Mutex;

/// In-memory chat memory keyed by session id. Adding a message with an id that already exists in the
/// session replaces it (so a streamed message re-sent by `ChatOutput` is an update, not a duplicate).
#[derive(Default)]
pub struct InMemoryMessageStore {
    sessions: Mutex<HashMap<String, Vec<LfMessage>>>,
}

impl InMemoryMessageStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }
    /// Known session ids.
    pub fn sessions(&self) -> Vec<String> {
        let mut v: Vec<String> = self.sessions.lock().keys().cloned().collect();
        v.sort();
        v
    }
    /// Drop every message of a session.
    pub fn clear_session(&self, session_id: &str) {
        self.sessions.lock().remove(session_id);
    }
}

#[async_trait]
impl Memory for InMemoryMessageStore {
    async fn messages(&self, session_id: &str, limit: Option<usize>) -> Result<Vec<LfMessage>, ComponentError> {
        let g = self.sessions.lock();
        let all = g.get(session_id).cloned().unwrap_or_default();
        Ok(match limit {
            Some(n) if all.len() > n => all[all.len() - n..].to_vec(),
            _ => all,
        })
    }

    async fn add(&self, session_id: &str, message: LfMessage) -> Result<(), ComponentError> {
        let mut g = self.sessions.lock();
        let list = g.entry(session_id.to_owned()).or_default();
        if let Some(id) = &message.id {
            if let Some(slot) = list.iter_mut().find(|m| m.id.as_ref() == Some(id)) {
                *slot = message;
                return Ok(());
            }
        }
        list.push(message);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Components
// ---------------------------------------------------------------------------------------------

use std::sync::Arc;

use weftra_core::value::{Data, Table};
use weftra_core::{Component, ComponentContext, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

fn memory_of(ctx: &ComponentContext, opts: &BuiltinOptions) -> Arc<dyn Memory> {
    match ctx.input("memory") {
        Some(FlowValue::Memory(m)) => m.clone(),
        _ => opts.memory.clone(),
    }
}

fn message_row(m: &LfMessage) -> serde_json::Map<String, Value> {
    let mut r = serde_json::Map::new();
    r.insert("text".into(), json!(m.text));
    r.insert("sender".into(), json!(m.sender));
    r.insert("sender_name".into(), json!(m.sender_name));
    r.insert("session_id".into(), json!(m.session_id));
    r.insert("timestamp".into(), json!(m.timestamp));
    r.insert("id".into(), json!(m.id));
    r
}

/// `Memory` ("Message History"): retrieve or store chat messages of a session.
pub struct MemoryComponent {
    opts: BuiltinOptions,
}

impl MemoryComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for MemoryComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Memory", "Message History", "models_and_agents")
            .description("Stores or retrieves stored chat messages from Langflow tables or an external memory.")
            .icon("message-square-more")
            .input(InputSpec::new("mode", "Mode", InputKind::Tab { options: vec!["Retrieve".into(), "Store".into()] }).value(json!("Retrieve")).real_time_refresh().info("Operation mode: Store messages or Retrieve messages."))
            .input(InputSpec::message_text("message", "Message").tool_mode().info("The chat message to be stored. (Store mode only)"))
            .input(InputSpec::handle("memory", "External Memory", &["Memory"]).info("Retrieve messages from an external memory. If empty, it will use the built-in memory."))
            .input(dropdown("sender_type", "Sender Type", &["Machine", "User", "Machine and User"], "Machine and User").advanced())
            .input(InputSpec::message_text("sender", "Sender").advanced().info("Filter by sender (retrieve) or sender of the stored message."))
            .input(InputSpec::message_text("sender_name", "Sender Name").advanced())
            .input(InputSpec::int("n_messages", "Number of Messages").value(json!(100)).advanced().info("Number of messages to retrieve."))
            .input(InputSpec::message_text("session_id", "Session ID").value(json!("")).advanced().info("The session ID of the chat. If empty, the current session ID parameter will be used."))
            .input(InputSpec::message_text("context_id", "Context ID").value(json!("")).advanced())
            .input(dropdown("order", "Order", &["Ascending", "Descending"], "Ascending").advanced().tool_mode())
            .input(InputSpec::multiline("template", "Template").value(json!("{sender_name}: {text}")).advanced().info("The template to use for formatting the data."))
            .output(OutputDef::new("messages_text", "Messages", &["Message"]).method("retrieve_messages_as_text"))
            .output(OutputDef::new("messages", "Data", &["Data", "JSON"]).method("retrieve_messages").no_tool())
            .output(OutputDef::new("dataframe", "Table", &["DataFrame", "Table"]).method("retrieve_messages_dataframe"))
            .output(OutputDef::new("stored_messages", "Stored Messages", &["Message"]).method("store_message").no_tool())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mem = memory_of(ctx, &self.opts);
        let session = opt(ctx, "session_id")?.unwrap_or_else(|| ctx.session_id.clone());
        let store_mode = opt(ctx, "mode")?.as_deref() == Some("Store");
        if output == "stored_messages" || (store_mode && opt(ctx, "message")?.is_some()) {
            let mut m = ctx.message("message")?;
            m.sender = opt(ctx, "sender")?.or(m.sender).or_else(|| Some(SENDER_USER.to_owned()));
            m.sender_name = opt(ctx, "sender_name")?.or(m.sender_name);
            m.session_id = Some(session.clone());
            mem.add(&session, m.clone()).await?;
            return Ok(FlowValue::Message(m));
        }
        let n = int_or(ctx, "n_messages", 100)?.max(0) as usize;
        let mut msgs = mem.messages(&session, None).await?;
        let sender_type = text_or(ctx, "sender_type", "Machine and User")?;
        msgs.retain(|m| match sender_type.as_str() {
            "Machine" => m.sender.as_deref() == Some(SENDER_AI),
            "User" => m.sender.as_deref() == Some(SENDER_USER),
            _ => true,
        });
        if let Some(s) = opt(ctx, "sender")? {
            msgs.retain(|m| m.sender.as_deref() == Some(s.as_str()));
        }
        if let Some(s) = opt(ctx, "sender_name")? {
            msgs.retain(|m| m.sender_name.as_deref() == Some(s.as_str()));
        }
        if msgs.len() > n {
            msgs = msgs.split_off(msgs.len() - n);
        }
        if opt(ctx, "order")?.as_deref() == Some("Descending") {
            msgs.reverse();
        }
        Ok(match output {
            "messages" => FlowValue::List(msgs.iter().map(|m| FlowValue::Data(Data::from_map(message_row(m)))).collect()),
            "dataframe" => FlowValue::Table(Table::from_rows(msgs.iter().map(message_row).collect())),
            _ => {
                let template = text_or(ctx, "template", "{sender_name}: {text}")?;
                message_value(msgs.iter().map(|m| format_data(&template, &Data::from_map(message_row(m)))).collect::<Vec<_>>().join("\n"))
            }
        })
    }
}

/// `StoreMessage`: write one message to the chat memory.
pub struct StoreMessage {
    opts: BuiltinOptions,
}

impl StoreMessage {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for StoreMessage {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("StoreMessage", "Message Store", "processing")
            .description("Stores a chat message or text into Langflow tables or an external memory.")
            .icon("message-square-text")
            .input(InputSpec::message_text("message", "Message").required().tool_mode().info("The chat message to be stored."))
            .input(InputSpec::handle("memory", "External Memory", &["Memory"]).info("The external memory to store the message. If empty, it will use the built-in memory."))
            .input(InputSpec::message_text("sender", "Sender").advanced().info("The sender of the message. Might be Machine or User."))
            .input(InputSpec::message_text("sender_name", "Sender Name").advanced())
            .input(InputSpec::message_text("session_id", "Session ID").value(json!("")).advanced())
            .output(OutputDef::new("stored_messages", "Stored Messages", &["Message"]).method("store_message"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mem = memory_of(ctx, &self.opts);
        let session = opt(ctx, "session_id")?.unwrap_or_else(|| ctx.session_id.clone());
        let mut m = ctx.message("message")?;
        m.sender = opt(ctx, "sender")?.or(m.sender).or_else(|| Some(SENDER_AI.to_owned()));
        m.sender_name = opt(ctx, "sender_name")?.or(m.sender_name).or_else(|| Some(SENDER_NAME_AI.to_owned()));
        m.session_id = Some(session.clone());
        if m.id.is_none() {
            m.id = Some(uuid::Uuid::new_v4().to_string());
        }
        mem.add(&session, m.clone()).await?;
        Ok(FlowValue::Message(m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stores_by_session_limits_and_upserts_by_id() {
        let s = InMemoryMessageStore::new();
        for i in 0..5 {
            let mut m = LfMessage::new(format!("m{i}"));
            m.id = Some(format!("id{i}"));
            s.add("a", m).await.unwrap();
        }
        s.add("b", LfMessage::new("other")).await.unwrap();
        let mut upd = LfMessage::new("m2-updated");
        upd.id = Some("id2".into());
        s.add("a", upd).await.unwrap();
        let all = s.messages("a", None).await.unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all[2].text, "m2-updated");
        let last2 = s.messages("a", Some(2)).await.unwrap();
        assert_eq!(last2.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["m3", "m4"]);
        assert_eq!(s.messages("b", None).await.unwrap().len(), 1);
        assert!(s.messages("nope", None).await.unwrap().is_empty());
        assert_eq!(s.sessions(), ["a", "b"]);
        s.clear_session("a");
        assert!(s.messages("a", None).await.unwrap().is_empty());
    }
}
