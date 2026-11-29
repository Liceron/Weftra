//! Chat prompt templates that produce provider-neutral [`Message`]s.

use std::collections::HashMap;

use nexura_core::{Message, NexuraError, Result};
use serde::{Deserialize, Serialize};

use super::{PromptTemplate, Values};

/// Roles a template can produce. Tool messages need a tool-call id, so they are not templated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    /// A system instruction.
    System,
    /// A message from the user (`user` or `human`).
    User,
    /// A message from the model (`assistant` or `ai`).
    Assistant,
}

impl ChatRole {
    /// Parse a role name. Accepts `system`, `user` / `human`, and `assistant` / `ai`.
    pub fn parse(name: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "system" => Ok(ChatRole::System),
            "user" | "human" => Ok(ChatRole::User),
            "assistant" | "ai" => Ok(ChatRole::Assistant),
            other => Err(NexuraError::validation(format!(
                "unsupported chat role '{other}' (expected system, user/human or assistant/ai)"
            ))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
        }
    }

    fn message(self, content: String) -> Message {
        match self {
            ChatRole::System => Message::system(content),
            ChatRole::User => Message::user(content),
            ChatRole::Assistant => Message::assistant(content),
        }
    }
}

/// A slot that is replaced by an existing list of messages (chat history, retrieved context).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagesPlaceholder {
    /// Key under which the messages are supplied to [`ChatPromptTemplate::format`].
    pub variable_name: String,
    /// When true, a missing value renders as no messages instead of an error.
    pub optional: bool,
}

impl MessagesPlaceholder {
    /// A required placeholder named `variable_name`.
    pub fn new(variable_name: impl Into<String>) -> Result<Self> {
        let variable_name = variable_name.into();
        if variable_name.trim().is_empty() {
            return Err(NexuraError::validation("messages placeholder name must not be empty"));
        }
        Ok(Self { variable_name, optional: false })
    }

    /// Allow the placeholder to be omitted at format time.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
}

/// One entry of a [`ChatPromptTemplate`].
#[derive(Debug, Clone, PartialEq)]
pub enum ChatMessageTemplate {
    /// A message whose text is a template.
    Message {
        /// Role of the produced message.
        role: ChatRole,
        /// Text template for the message content.
        template: PromptTemplate,
    },
    /// A slot filled with caller-supplied messages.
    Placeholder(MessagesPlaceholder),
}

/// An ordered list of templated messages and placeholders.
///
/// ```
/// use nexura_text::{ChatPromptTemplate, prompt::values};
/// use nexura_core::Message;
/// use std::collections::HashMap;
///
/// let chat = ChatPromptTemplate::from_messages([
///     ("system", "You answer about {topic}."),
///     ("human", "{question}"),
/// ]).unwrap();
/// let msgs = chat.format(&values([("topic", "Rust"), ("question", "what is a crate?")]), &HashMap::new()).unwrap();
/// assert_eq!(msgs.len(), 2);
/// assert_eq!(msgs[1], Message::user("what is a crate?"));
/// ```
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatPromptTemplate {
    messages: Vec<ChatMessageTemplate>,
}

impl ChatPromptTemplate {
    /// An empty template.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from `(role, template)` pairs. Roles are `system`, `user`/`human` and
    /// `assistant`/`ai`.
    pub fn from_messages<I, R, T>(items: I) -> Result<Self>
    where
        I: IntoIterator<Item = (R, T)>,
        R: AsRef<str>,
        T: AsRef<str>,
    {
        let mut chat = Self::new();
        for (role, template) in items {
            chat = chat.push_message(role.as_ref(), template.as_ref())?;
        }
        Ok(chat)
    }

    /// Append a templated message.
    pub fn push_message(mut self, role: &str, template: &str) -> Result<Self> {
        let role = ChatRole::parse(role)?;
        let template = PromptTemplate::new(template)?;
        self.messages.push(ChatMessageTemplate::Message { role, template });
        Ok(self)
    }

    /// Append a placeholder for a list of messages.
    pub fn push_placeholder(mut self, placeholder: MessagesPlaceholder) -> Self {
        self.messages.push(ChatMessageTemplate::Placeholder(placeholder));
        self
    }

    /// The entries in order.
    pub fn messages(&self) -> &[ChatMessageTemplate] {
        &self.messages
    }

    /// Text variables and required placeholder names, in order of first appearance.
    pub fn input_variables(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let mut add = |name: &str| {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        };
        for entry in &self.messages {
            match entry {
                ChatMessageTemplate::Message { template, .. } => {
                    template.input_variables().iter().for_each(|v| add(v));
                }
                ChatMessageTemplate::Placeholder(p) if !p.optional => add(&p.variable_name),
                ChatMessageTemplate::Placeholder(_) => {}
            }
        }
        names
    }

    /// Render to messages. `values` fills the text variables; `placeholders` supplies the message
    /// lists for each placeholder name.
    pub fn format(&self, values: &Values, placeholders: &HashMap<String, Vec<Message>>) -> Result<Vec<Message>> {
        let mut out = Vec::new();
        for entry in &self.messages {
            match entry {
                ChatMessageTemplate::Message { role, template } => {
                    let content = template.format(values)?;
                    out.push(role.message(content));
                }
                ChatMessageTemplate::Placeholder(p) => match placeholders.get(&p.variable_name) {
                    Some(msgs) => out.extend(msgs.iter().cloned()),
                    None if p.optional => {}
                    None => {
                        return Err(NexuraError::validation(format!(
                            "missing messages for placeholder '{}'",
                            p.variable_name
                        )));
                    }
                },
            }
        }
        Ok(out)
    }
}

/// Serialized form of one entry.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatEntryRepr {
    Message { role: String, template: String },
    Placeholder {
        variable_name: String,
        #[serde(default)]
        optional: bool,
    },
}

/// Serialized form of a chat template.
#[derive(Debug, Serialize, Deserialize)]
struct ChatPromptTemplateRepr {
    messages: Vec<ChatEntryRepr>,
}

impl From<ChatPromptTemplate> for ChatPromptTemplateRepr {
    fn from(chat: ChatPromptTemplate) -> Self {
        let messages = chat
            .messages
            .into_iter()
            .map(|entry| match entry {
                ChatMessageTemplate::Message { role, template } => ChatEntryRepr::Message {
                    role: role.name().to_string(),
                    template: template.template().to_string(),
                },
                ChatMessageTemplate::Placeholder(p) => {
                    ChatEntryRepr::Placeholder { variable_name: p.variable_name, optional: p.optional }
                }
            })
            .collect();
        Self { messages }
    }
}

impl TryFrom<ChatPromptTemplateRepr> for ChatPromptTemplate {
    type Error = NexuraError;

    fn try_from(repr: ChatPromptTemplateRepr) -> Result<Self> {
        let mut chat = ChatPromptTemplate::new();
        for entry in repr.messages {
            chat = match entry {
                ChatEntryRepr::Message { role, template } => chat.push_message(&role, &template)?,
                ChatEntryRepr::Placeholder { variable_name, optional } => {
                    let mut p = MessagesPlaceholder::new(variable_name)?;
                    if optional {
                        p = p.optional();
                    }
                    chat.push_placeholder(p)
                }
            };
        }
        Ok(chat)
    }
}

impl Serialize for ChatPromptTemplate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        ChatPromptTemplateRepr::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ChatPromptTemplate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let repr = ChatPromptTemplateRepr::deserialize(deserializer)?;
        ChatPromptTemplate::try_from(repr).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::values;

    fn no_placeholders() -> HashMap<String, Vec<Message>> {
        HashMap::new()
    }

    #[test]
    fn roles_map_to_messages() {
        let chat = ChatPromptTemplate::from_messages([
            ("system", "sys {a}"),
            ("human", "user {a}"),
            ("ai", "asst {a}"),
            ("assistant", "asst2"),
            ("user", "u2"),
        ])
        .unwrap();
        let msgs = chat.format(&values([("a", "X")]), &no_placeholders()).unwrap();
        assert_eq!(
            msgs,
            vec![
                Message::system("sys X"),
                Message::user("user X"),
                Message::assistant("asst X"),
                Message::assistant("asst2"),
                Message::user("u2"),
            ]
        );
    }

    #[test]
    fn role_parsing_is_case_insensitive_and_rejects_tool() {
        assert_eq!(ChatRole::parse(" System ").unwrap(), ChatRole::System);
        assert!(ChatRole::parse("tool").is_err());
        assert!(ChatRole::parse("placeholder").is_err());
        assert!(ChatRole::parse("").is_err());
    }

    #[test]
    fn placeholder_is_expanded_in_position() {
        let chat = ChatPromptTemplate::new()
            .push_message("system", "be nice")
            .unwrap()
            .push_placeholder(MessagesPlaceholder::new("history").unwrap())
            .push_message("user", "{q}")
            .unwrap();
        let mut ph = HashMap::new();
        ph.insert("history".to_string(), vec![Message::user("hi"), Message::assistant("hello")]);
        let msgs = chat.format(&values([("q", "next?")]), &ph).unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[1], Message::user("hi"));
        assert_eq!(msgs[3], Message::user("next?"));
    }

    #[test]
    fn missing_required_placeholder_is_an_error() {
        let chat = ChatPromptTemplate::new().push_placeholder(MessagesPlaceholder::new("history").unwrap());
        let err = chat.format(&Values::new(), &no_placeholders()).unwrap_err();
        assert!(err.to_string().contains("history"));
    }

    #[test]
    fn optional_placeholder_may_be_omitted() {
        let chat = ChatPromptTemplate::new()
            .push_placeholder(MessagesPlaceholder::new("history").unwrap().optional())
            .push_message("user", "{q}")
            .unwrap();
        assert_eq!(chat.input_variables(), vec!["q"]);
        let msgs = chat.format(&values([("q", "x")]), &no_placeholders()).unwrap();
        assert_eq!(msgs, vec![Message::user("x")]);
    }

    #[test]
    fn missing_text_variable_is_an_error() {
        let chat = ChatPromptTemplate::from_messages([("user", "{a} {b}")]).unwrap();
        assert!(chat.format(&values([("a", "1")]), &no_placeholders()).is_err());
    }

    #[test]
    fn input_variables_are_deduplicated_in_order() {
        let chat = ChatPromptTemplate::from_messages([("system", "{b}"), ("user", "{a} {b}")])
            .unwrap()
            .push_placeholder(MessagesPlaceholder::new("hist").unwrap());
        assert_eq!(chat.input_variables(), vec!["b", "a", "hist"]);
    }

    #[test]
    fn invalid_role_and_empty_placeholder_are_rejected() {
        assert!(ChatPromptTemplate::from_messages([("tool", "x")]).is_err());
        assert!(MessagesPlaceholder::new("  ").is_err());
    }

    #[test]
    fn unicode_content() {
        let chat = ChatPromptTemplate::from_messages([("user", "こんにちは {name}")]).unwrap();
        let msgs = chat.format(&values([("name", "世界")]), &no_placeholders()).unwrap();
        assert_eq!(msgs[0].content.as_deref(), Some("こんにちは 世界"));
    }

    #[test]
    fn serde_round_trip() {
        let chat = ChatPromptTemplate::from_messages([("system", "s {a}"), ("user", "{q}")])
            .unwrap()
            .push_placeholder(MessagesPlaceholder::new("hist").unwrap().optional());
        let json = serde_json::to_value(&chat).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"messages": [
                {"type": "message", "role": "system", "template": "s {a}"},
                {"type": "message", "role": "user", "template": "{q}"},
                {"type": "placeholder", "variable_name": "hist", "optional": true},
            ]})
        );
        let back: ChatPromptTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, chat);
    }

    #[test]
    fn deserialize_rejects_bad_role_or_template() {
        let bad_role = serde_json::json!({"messages": [{"type": "message", "role": "tool", "template": "x"}]});
        assert!(serde_json::from_value::<ChatPromptTemplate>(bad_role).is_err());
        let bad_tpl = serde_json::json!({"messages": [{"type": "message", "role": "user", "template": "{a:>2}"}]});
        assert!(serde_json::from_value::<ChatPromptTemplate>(bad_tpl).is_err());
    }
}
