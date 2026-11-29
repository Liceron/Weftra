//! Runtime values flowing along edges, their type names, conversions and the edge
//! type-compatibility rule.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::vectorstore::Document;
use nexura_core::{ChatModel, DynTool, EmbeddingModel, Role, VectorStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};

use crate::error::ComponentError;
use crate::wire::TemplateField;

/// A secret string. `Debug`, JSON and event serialisation redact it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap a secret.
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    /// The raw secret. Only components that talk to the provider should call this.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(*****)")
    }
}

/// Redaction marker used in displays and events.
pub const REDACTED: &str = "*****";

/// Langflow `Message`: chat text plus sender, session and display properties.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LfMessage {
    /// Message text.
    #[serde(default)]
    pub text: String,
    /// `User` or `Machine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Display name of the sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    /// Chat session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional context id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    /// Flow that produced the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    /// Component that produced the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component_id: Option<String>,
    /// `YYYY-MM-DD HH:MM:SS UTC` / ISO timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Attached files / images.
    #[serde(default)]
    pub files: Vec<Value>,
    /// Error flag.
    #[serde(default)]
    pub error: bool,
    /// Edited flag.
    #[serde(default)]
    pub edit: bool,
    /// `{source{id,display_name,source}, icon, state, usage, ...}`.
    #[serde(default)]
    pub properties: Map<String, Value>,
    /// `message`, `error`, `warning`, `info`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Structured content blocks (tool use, reasoning, ...).
    #[serde(default)]
    pub content_blocks: Vec<Value>,
    /// Stored message id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl LfMessage {
    /// A message with only text.
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Self::default() }
    }
    /// Set the sender.
    pub fn with_sender(mut self, sender: &str, name: &str) -> Self {
        self.sender = Some(sender.into());
        self.sender_name = Some(name.into());
        self
    }
    /// Map to a nexura-core chat message (`User` -> user, `System` -> system, anything else -> assistant).
    pub fn to_chat_message(&self) -> nexura_core::Message {
        let mut m = match self.sender.as_deref() {
            Some("User") => nexura_core::Message::user(self.text.clone()),
            Some("System") => nexura_core::Message::system(self.text.clone()),
            _ => nexura_core::Message::assistant(self.text.clone()),
        };
        if let Some(n) = &self.sender_name {
            m = m.with_name(n.clone());
        }
        if let Some(id) = &self.id {
            m = m.with_id(id.clone());
        }
        m
    }
    /// Map from a nexura-core chat message.
    pub fn from_chat_message(m: &nexura_core::Message) -> Self {
        let sender = match m.role {
            Role::User => "User",
            Role::System => "System",
            _ => "Machine",
        };
        Self {
            text: m.text().to_owned(),
            sender: Some(sender.into()),
            sender_name: m.name.clone(),
            id: m.id.clone(),
            ..Self::default()
        }
    }
    /// JSON dump (the `add_message` event body).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Langflow `Data` / `JSON`: an object with a designated text key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Data {
    /// Key holding the text.
    pub text_key: String,
    /// The payload.
    pub data: Map<String, Value>,
    /// Text returned when `text_key` is missing.
    #[serde(default)]
    pub default_value: String,
}

impl Default for Data {
    fn default() -> Self {
        Self { text_key: "text".into(), data: Map::new(), default_value: String::new() }
    }
}

impl Data {
    /// `Data(text=..)`.
    pub fn from_text(text: impl Into<String>) -> Self {
        let mut data = Map::new();
        data.insert("text".into(), Value::String(text.into()));
        Self { data, ..Self::default() }
    }
    /// Wrap an object.
    pub fn from_map(data: Map<String, Value>) -> Self {
        Self { data, ..Self::default() }
    }
    /// The text under `text_key`, stringifying non-string values, else the default.
    pub fn get_text(&self) -> String {
        match self.data.get(&self.text_key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => self.default_value.clone(),
            Some(other) => other.to_string(),
        }
    }
    /// Convert to a nexura-core document: text becomes `page_content`, the rest metadata.
    pub fn to_document(&self) -> Document {
        let mut meta = self.data.clone();
        meta.remove(&self.text_key);
        let mut d = Document::new(self.get_text());
        d.metadata = meta;
        d
    }
    /// Convert from a nexura-core document.
    pub fn from_document(doc: &Document) -> Self {
        let mut data = doc.metadata.clone();
        data.insert("text".into(), Value::String(doc.page_content.clone()));
        Self { data, ..Self::default() }
    }
}

/// Langflow `DataFrame` / `Table`: ordered rows of objects.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Table {
    /// Column order.
    pub columns: Vec<String>,
    /// Rows.
    pub rows: Vec<Map<String, Value>>,
}

impl Table {
    /// Build from rows, deriving columns from first appearance.
    pub fn from_rows(rows: Vec<Map<String, Value>>) -> Self {
        let mut columns: Vec<String> = Vec::new();
        for r in &rows {
            for k in r.keys() {
                if !columns.contains(k) {
                    columns.push(k.clone());
                }
            }
        }
        Self { columns, rows }
    }
    /// Rows as `Data` values.
    pub fn to_data_list(&self) -> Vec<Data> {
        self.rows.iter().cloned().map(Data::from_map).collect()
    }
    /// Rows as documents (text column `text`).
    pub fn to_documents(&self) -> Vec<Document> {
        self.to_data_list().iter().map(Data::to_document).collect()
    }
    /// JSON array of row objects (the wire serialisation).
    pub fn to_json(&self) -> Value {
        Value::Array(self.rows.iter().cloned().map(Value::Object).collect())
    }
}

/// A retriever handle (not in nexura-core; defined here).
#[async_trait]
pub trait Retriever: Send + Sync {
    /// Fetch the `k` documents most relevant to `query`.
    async fn retrieve(&self, query: &str, k: usize) -> Result<Vec<Document>, ComponentError>;
}

/// A chat-memory handle (not in nexura-core; defined here).
#[async_trait]
pub trait Memory: Send + Sync {
    /// Messages of a session, oldest first, optionally limited to the last `limit`.
    async fn messages(&self, session_id: &str, limit: Option<usize>) -> Result<Vec<LfMessage>, ComponentError>;
    /// Append a message.
    async fn add(&self, session_id: &str, message: LfMessage) -> Result<(), ComponentError>;
}

/// A value on an edge or in an input.
// `Message` is by far the most common payload; boxing it would make every consumer pay an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum FlowValue {
    /// Absent / `None`.
    Null,
    /// Chat message.
    Message(LfMessage),
    /// `Data` / `JSON` object.
    Data(Data),
    /// `DataFrame` / `Table`.
    Table(Table),
    /// Plain text.
    Text(String),
    /// Number.
    Number(Number),
    /// Boolean.
    Bool(bool),
    /// Arbitrary JSON (dicts, lists of scalars).
    Json(Value),
    /// A list of values (list inputs, loop items).
    List(Vec<FlowValue>),
    /// Tools (`Tool` handle lists).
    Tools(Vec<DynTool>),
    /// Language model handle.
    Model(Arc<dyn ChatModel>),
    /// Embeddings handle.
    Embeddings(Arc<dyn EmbeddingModel>),
    /// Vector store handle.
    VectorStore(Arc<dyn VectorStore>),
    /// Retriever handle.
    Retriever(Arc<dyn Retriever>),
    /// Memory handle.
    Memory(Arc<dyn Memory>),
    /// A secret (never printed).
    Secret(Secret),
}

impl fmt::Debug for FlowValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowValue::Null => write!(f, "Null"),
            FlowValue::Message(m) => write!(f, "Message({:?})", m.text),
            FlowValue::Data(d) => write!(f, "Data({:?})", d.data),
            FlowValue::Table(t) => write!(f, "Table({} rows)", t.rows.len()),
            FlowValue::Text(s) => write!(f, "Text({s:?})"),
            FlowValue::Number(n) => write!(f, "Number({n})"),
            FlowValue::Bool(b) => write!(f, "Bool({b})"),
            FlowValue::Json(v) => write!(f, "Json({v})"),
            FlowValue::List(l) => f.debug_list().entries(l).finish(),
            FlowValue::Tools(t) => write!(f, "Tools({})", t.iter().map(|x| x.name()).collect::<Vec<_>>().join(",")),
            FlowValue::Model(m) => write!(f, "Model({})", m.model_id()),
            FlowValue::Embeddings(m) => write!(f, "Embeddings({})", m.model_id()),
            FlowValue::VectorStore(s) => write!(f, "VectorStore({})", s.backend()),
            FlowValue::Retriever(_) => write!(f, "Retriever"),
            FlowValue::Memory(_) => write!(f, "Memory"),
            FlowValue::Secret(_) => write!(f, "Secret(*****)"),
        }
    }
}

impl From<&str> for FlowValue {
    fn from(s: &str) -> Self {
        FlowValue::Text(s.to_owned())
    }
}
impl From<String> for FlowValue {
    fn from(s: String) -> Self {
        FlowValue::Text(s)
    }
}
impl From<LfMessage> for FlowValue {
    fn from(m: LfMessage) -> Self {
        FlowValue::Message(m)
    }
}
impl From<Data> for FlowValue {
    fn from(d: Data) -> Self {
        FlowValue::Data(d)
    }
}
impl From<Table> for FlowValue {
    fn from(t: Table) -> Self {
        FlowValue::Table(t)
    }
}
impl From<bool> for FlowValue {
    fn from(b: bool) -> Self {
        FlowValue::Bool(b)
    }
}
impl From<i64> for FlowValue {
    fn from(n: i64) -> Self {
        FlowValue::Number(n.into())
    }
}
impl From<f64> for FlowValue {
    fn from(n: f64) -> Self {
        Number::from_f64(n).map(FlowValue::Number).unwrap_or(FlowValue::Null)
    }
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

impl FlowValue {
    /// The type names this value carries on handles (`Message` -> `["Message"]`,
    /// `Data` -> `["Data","JSON"]`, `Table` -> `["DataFrame","Table"]`, ...).
    pub fn type_names(&self) -> Vec<String> {
        match self {
            FlowValue::Null => vec![],
            FlowValue::Message(_) => names(&["Message"]),
            FlowValue::Data(_) => names(&["Data", "JSON"]),
            FlowValue::Table(_) => names(&["DataFrame", "Table"]),
            FlowValue::Text(_) | FlowValue::Secret(_) => names(&["Text", "str"]),
            FlowValue::Number(n) => {
                if n.is_f64() { names(&["float", "Number"]) } else { names(&["int", "Number"]) }
            }
            FlowValue::Bool(_) => names(&["bool"]),
            FlowValue::Json(_) => names(&["JSON", "dict"]),
            FlowValue::List(items) => items.first().map(FlowValue::type_names).unwrap_or_default(),
            FlowValue::Tools(_) => names(&["Tool"]),
            FlowValue::Model(_) => names(&["LanguageModel"]),
            FlowValue::Embeddings(_) => names(&["Embeddings"]),
            FlowValue::VectorStore(_) => names(&["VectorStore"]),
            FlowValue::Retriever(_) => names(&["Retriever"]),
            FlowValue::Memory(_) => names(&["Memory", "BaseChatMemory"]),
        }
    }

    /// True for `Null`.
    pub fn is_null(&self) -> bool {
        matches!(self, FlowValue::Null)
    }

    /// Short human description of the variant (for error messages).
    pub fn kind(&self) -> &'static str {
        match self {
            FlowValue::Null => "Null",
            FlowValue::Message(_) => "Message",
            FlowValue::Data(_) => "Data",
            FlowValue::Table(_) => "Table",
            FlowValue::Text(_) => "Text",
            FlowValue::Number(_) => "Number",
            FlowValue::Bool(_) => "Bool",
            FlowValue::Json(_) => "Json",
            FlowValue::List(_) => "List",
            FlowValue::Tools(_) => "Tools",
            FlowValue::Model(_) => "Model",
            FlowValue::Embeddings(_) => "Embeddings",
            FlowValue::VectorStore(_) => "VectorStore",
            FlowValue::Retriever(_) => "Retriever",
            FlowValue::Memory(_) => "Memory",
            FlowValue::Secret(_) => "Secret",
        }
    }

    /// Serialise for results, artifacts and events. Secrets are redacted; handles are described.
    pub fn to_json(&self) -> Value {
        match self {
            FlowValue::Null => Value::Null,
            FlowValue::Message(m) => m.to_json(),
            FlowValue::Data(d) => Value::Object(d.data.clone()),
            FlowValue::Table(t) => t.to_json(),
            FlowValue::Text(s) => Value::String(s.clone()),
            FlowValue::Number(n) => Value::Number(n.clone()),
            FlowValue::Bool(b) => Value::Bool(*b),
            FlowValue::Json(v) => v.clone(),
            FlowValue::List(l) => Value::Array(l.iter().map(FlowValue::to_json).collect()),
            FlowValue::Tools(t) => Value::Array(
                t.iter()
                    .map(|x| {
                        let s = x.spec();
                        json!({"name": s.name, "description": s.description})
                    })
                    .collect(),
            ),
            FlowValue::Model(m) => json!({"type": "LanguageModel", "model_id": m.model_id()}),
            FlowValue::Embeddings(m) => json!({"type": "Embeddings", "model_id": m.model_id()}),
            FlowValue::VectorStore(s) => json!({"type": "VectorStore", "backend": s.backend()}),
            FlowValue::Retriever(_) => json!({"type": "Retriever"}),
            FlowValue::Memory(_) => json!({"type": "Memory"}),
            FlowValue::Secret(_) => Value::String(REDACTED.into()),
        }
    }

    /// Langflow artifact type shown in the UI (`text`, `message`, `record`, `object`, `array`, `unknown`).
    pub fn artifact_type(&self) -> &'static str {
        match self {
            FlowValue::Text(_) | FlowValue::Secret(_) => "text",
            FlowValue::Message(_) => "message",
            FlowValue::Data(_) => "record",
            FlowValue::Table(_) | FlowValue::List(_) => "array",
            FlowValue::Json(Value::Array(_)) => "array",
            FlowValue::Json(_) => "object",
            FlowValue::Number(_) | FlowValue::Bool(_) => "text",
            FlowValue::Null => "unknown",
            _ => "object",
        }
    }

    /// Repr string used in `params`/artifacts (truncated).
    pub fn repr(&self) -> String {
        let s = match self {
            FlowValue::Text(s) => s.clone(),
            FlowValue::Message(m) => m.text.clone(),
            other => other.to_json().to_string(),
        };
        if s.chars().count() > 2000 { s.chars().take(2000).collect::<String>() + "..." } else { s }
    }

    /// `{repr, raw, type}` artifact entry.
    pub fn artifact(&self) -> Value {
        json!({"repr": self.repr(), "raw": self.to_json(), "type": self.artifact_type()})
    }

    // ---- conversions -------------------------------------------------------------------

    /// Convert to text: Message -> text, Data -> `text_key`, Table -> JSON rows, lists joined by newlines.
    pub fn to_text(&self) -> Result<String, ComponentError> {
        Ok(match self {
            FlowValue::Null => String::new(),
            FlowValue::Text(s) => s.clone(),
            FlowValue::Secret(s) => s.expose().to_owned(),
            FlowValue::Message(m) => m.text.clone(),
            FlowValue::Data(d) => d.get_text(),
            FlowValue::Table(t) => t.to_json().to_string(),
            FlowValue::Number(n) => n.to_string(),
            FlowValue::Bool(b) => b.to_string(),
            FlowValue::Json(Value::String(s)) => s.clone(),
            FlowValue::Json(v) => v.to_string(),
            FlowValue::List(l) => l.iter().map(FlowValue::to_text).collect::<Result<Vec<_>, _>>()?.join("\n"),
            other => return Err(ComponentError::build(format!("cannot convert {} to text", other.kind()))),
        })
    }

    /// Convert to a message (text becomes the message text).
    pub fn to_message(&self) -> Result<LfMessage, ComponentError> {
        match self {
            FlowValue::Message(m) => Ok(m.clone()),
            FlowValue::Data(d) => {
                let mut m = LfMessage::new(d.get_text());
                m.sender = d.data.get("sender").and_then(Value::as_str).map(str::to_owned);
                m.sender_name = d.data.get("sender_name").and_then(Value::as_str).map(str::to_owned);
                m.session_id = d.data.get("session_id").and_then(Value::as_str).map(str::to_owned);
                Ok(m)
            }
            other => Ok(LfMessage::new(other.to_text()?)),
        }
    }

    /// Convert to `Data`: Message -> its dump, text -> `{text}`, objects wrapped, a one-row table unwrapped.
    pub fn to_data(&self) -> Result<Data, ComponentError> {
        match self {
            FlowValue::Data(d) => Ok(d.clone()),
            FlowValue::Message(m) => match m.to_json() {
                Value::Object(map) => Ok(Data::from_map(map)),
                _ => Ok(Data::from_text(m.text.clone())),
            },
            FlowValue::Json(Value::Object(o)) => Ok(Data::from_map(o.clone())),
            FlowValue::Table(t) if t.rows.len() == 1 => Ok(Data::from_map(t.rows[0].clone())),
            FlowValue::Table(t) => {
                let mut m = Map::new();
                m.insert("rows".into(), t.to_json());
                Ok(Data::from_map(m))
            }
            FlowValue::List(l) if l.len() == 1 => l[0].to_data(),
            FlowValue::Null => Ok(Data::default()),
            other => Ok(Data::from_text(other.to_text()?)),
        }
    }

    /// Convert to a table: Data -> one row, lists of Data/objects -> rows, Message -> its dump, text -> `{text}`.
    pub fn to_table(&self) -> Result<Table, ComponentError> {
        match self {
            FlowValue::Table(t) => Ok(t.clone()),
            FlowValue::Json(Value::Array(a)) => {
                let mut rows = Vec::new();
                for x in a {
                    rows.push(match x {
                        Value::Object(o) => o.clone(),
                        other => {
                            let mut m = Map::new();
                            m.insert("text".into(), other.clone());
                            m
                        }
                    });
                }
                Ok(Table::from_rows(rows))
            }
            FlowValue::List(l) => {
                let mut rows = Vec::new();
                for x in l {
                    match x {
                        FlowValue::Table(t) => rows.extend(t.rows.clone()),
                        other => rows.push(other.to_data()?.data),
                    }
                }
                Ok(Table::from_rows(rows))
            }
            FlowValue::Null => Ok(Table::default()),
            other => Ok(Table::from_rows(vec![other.to_data()?.data])),
        }
    }

    /// Items to iterate: a table's rows as `Data`, a list's items, anything else as one item.
    pub fn items(&self) -> Vec<FlowValue> {
        match self {
            FlowValue::Table(t) => t.to_data_list().into_iter().map(FlowValue::Data).collect(),
            FlowValue::List(l) => l.clone(),
            FlowValue::Json(Value::Array(a)) => a.iter().cloned().map(FlowValue::Json).collect(),
            FlowValue::Null => vec![],
            other => vec![other.clone()],
        }
    }

    /// Convert to a number (text is parsed, booleans become 0/1).
    pub fn to_number(&self) -> Result<Number, ComponentError> {
        match self {
            FlowValue::Number(n) => Ok(n.clone()),
            FlowValue::Bool(b) => Ok(i64::from(*b).into()),
            FlowValue::Json(Value::Number(n)) => Ok(n.clone()),
            other => {
                let t = other.to_text()?;
                let t = t.trim();
                if let Ok(i) = t.parse::<i64>() {
                    return Ok(i.into());
                }
                t.parse::<f64>()
                    .ok()
                    .and_then(Number::from_f64)
                    .ok_or_else(|| ComponentError::build(format!("cannot convert {t:?} to a number")))
            }
        }
    }

    /// Convert to a boolean (`true/false/1/0/yes/no/on/off` text accepted).
    pub fn to_bool(&self) -> Result<bool, ComponentError> {
        match self {
            FlowValue::Bool(b) => Ok(*b),
            FlowValue::Number(n) => Ok(n.as_f64().unwrap_or(0.0) != 0.0),
            FlowValue::Null => Ok(false),
            other => match other.to_text()?.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" | "" => Ok(false),
                t => Err(ComponentError::build(format!("cannot convert {t:?} to a boolean"))),
            },
        }
    }

    /// Convert to plain JSON (objects stay objects; text that parses as an object/array is parsed).
    pub fn to_json_value(&self) -> Value {
        match self {
            FlowValue::Json(v) => v.clone(),
            FlowValue::Text(s) => serde_json::from_str::<Value>(s).ok().filter(|v| v.is_object() || v.is_array()).unwrap_or_else(|| Value::String(s.clone())),
            other => other.to_json(),
        }
    }
}

/// How the engine converts a value arriving on an edge before the component sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coercion {
    /// Convert to [`FlowValue::Text`] (Message -> text, Data -> `text_key`, ...).
    Text,
    /// Keep Message/Data/Table as they are; wrap other scalars into a Message.
    MessageLike,
    /// Convert to [`FlowValue::Data`].
    Data,
    /// Convert to [`FlowValue::Table`].
    Table,
    /// Convert to an integer-or-float number.
    Number,
    /// Convert to a boolean.
    Bool,
    /// Convert to plain JSON.
    Json,
    /// Hand the value to the component unchanged (handles, tools, models, ...).
    Passthrough,
}

impl Coercion {
    /// Pick the coercion for a template field from its `_input_type`, falling back to the wire `type`.
    pub fn for_field(f: &TemplateField) -> Coercion {
        match f.input_type.as_str() {
            Some(
                "MessageTextInput" | "StrInput" | "MultilineInput" | "SecretStrInput" | "MultilineSecretInput" | "DropdownInput" | "PromptInput"
                | "MustachePromptInput" | "QueryInput" | "TabInput" | "FileInput" | "CodeInput" | "LinkInput",
            ) => return Coercion::Text,
            Some("MessageInput") => return Coercion::MessageLike,
            Some("IntInput" | "FloatInput" | "SliderInput") => return Coercion::Number,
            Some("BoolInput") => return Coercion::Bool,
            Some("DictInput" | "NestedDictInput") => return Coercion::Json,
            Some("DataInput" | "JSONInput") => return Coercion::Data,
            Some("DataFrameInput" | "TableInput") => return Coercion::Table,
            Some(_) => return Coercion::Passthrough,
            None => {}
        }
        match f.type_name() {
            "str" => {
                let it = f.input_types_slice();
                if it.iter().any(|t| matches!(t.as_str(), "Data" | "JSON" | "DataFrame" | "Table")) {
                    Coercion::MessageLike
                } else {
                    Coercion::Text
                }
            }
            "prompt" | "mustache" | "file" | "code" | "link" | "query" | "tab" => Coercion::Text,
            "int" | "float" | "slider" => Coercion::Number,
            "bool" => Coercion::Bool,
            "dict" | "NestedDict" => Coercion::Json,
            "table" => Coercion::Table,
            _ => Coercion::Passthrough,
        }
    }

    /// Apply the coercion to one value.
    pub fn apply(self, v: FlowValue) -> Result<FlowValue, ComponentError> {
        if v.is_null() {
            return Ok(v);
        }
        Ok(match self {
            Coercion::Passthrough => v,
            Coercion::Text => match v {
                FlowValue::Secret(_) => v,
                other => FlowValue::Text(other.to_text()?),
            },
            Coercion::MessageLike => match v {
                FlowValue::Message(_) | FlowValue::Data(_) | FlowValue::Table(_) => v,
                other => FlowValue::Message(other.to_message()?),
            },
            Coercion::Data => FlowValue::Data(v.to_data()?),
            Coercion::Table => FlowValue::Table(v.to_table()?),
            Coercion::Number => FlowValue::Number(v.to_number()?),
            Coercion::Bool => FlowValue::Bool(v.to_bool()?),
            Coercion::Json => FlowValue::Json(v.to_json_value()),
        })
    }
}

/// Langflow `TYPE_MIGRATIONS`: `Data` -> `JSON`, `DataFrame` -> `Table`.
pub fn migrate_type(t: &str) -> &str {
    match t {
        "Data" => "JSON",
        "DataFrame" => "Table",
        other => other,
    }
}

/// The engine's edge type-compatibility rule: true when for some `o` in `out` and `i` in `inp`,
/// `i` is `o` or `migrate(o)`, or `migrate(i)` is `o` or `migrate(o)`.
pub fn types_compatible<A: AsRef<str>, B: AsRef<str>>(out: &[A], inp: &[B]) -> bool {
    out.iter().any(|o| {
        let o = o.as_ref();
        let mo = migrate_type(o);
        inp.iter().any(|i| {
            let i = i.as_ref();
            i == o || i == mo || migrate_type(i) == o || migrate_type(i) == mo
        })
    })
}

/// First type of `out` compatible with some type of `inp` (Langflow `matched_type`).
pub fn first_matching_type<A: AsRef<str>, B: AsRef<str>>(out: &[A], inp: &[B]) -> Option<String> {
    out.iter().find(|o| types_compatible(&[o.as_ref()], inp)).map(|o| o.as_ref().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_json_and_dataframe_table_are_interchangeable() {
        assert!(types_compatible(&["Data"], &["JSON"]));
        assert!(types_compatible(&["JSON"], &["Data"]));
        assert!(types_compatible(&["DataFrame"], &["Table"]));
        assert!(types_compatible(&["Table"], &["DataFrame"]));
        assert!(types_compatible(&["Message"], &["Data", "Message"]));
        assert!(!types_compatible(&["Message"], &["Data", "Table"]));
        assert!(!types_compatible::<&str, &str>(&[], &["Message"]));
        assert_eq!(first_matching_type(&["Tool", "Message"], &["Message"]).as_deref(), Some("Message"));
    }

    #[test]
    fn conversions_follow_the_documented_rules() {
        let m = FlowValue::Message(LfMessage::new("hi").with_sender("User", "U"));
        assert_eq!(m.to_text().unwrap(), "hi");
        let d = m.to_data().unwrap();
        assert_eq!(d.get_text(), "hi");
        assert_eq!(d.data["sender"], "User");
        let t = FlowValue::Text("x".into()).to_table().unwrap();
        assert_eq!(t.rows.len(), 1);
        assert_eq!(t.columns, vec!["text"]);
        let tbl = Table::from_rows(vec![Data::from_text("a").data, Data::from_text("b").data]);
        assert_eq!(FlowValue::Table(tbl.clone()).items().len(), 2);
        assert_eq!(FlowValue::Table(tbl).to_data().unwrap().data["rows"].as_array().unwrap().len(), 2);
        assert_eq!(FlowValue::Text("3".into()).to_number().unwrap().as_i64(), Some(3));
        assert!(FlowValue::Text("Yes".into()).to_bool().unwrap());
        assert!(FlowValue::Text("maybe".into()).to_bool().is_err());
    }

    #[test]
    fn coercion_is_chosen_from_the_template_field() {
        let mut f = TemplateField { input_type: "MessageTextInput".to_owned().into(), ..TemplateField::default() };
        assert_eq!(Coercion::for_field(&f), Coercion::Text);
        f.input_type = Default::default();
        f.ty = "str".to_owned().into();
        f.input_types = vec!["Data".to_owned(), "Message".to_owned()].into();
        assert_eq!(Coercion::for_field(&f), Coercion::MessageLike);
        f.input_types = vec!["Message".to_owned()].into();
        assert_eq!(Coercion::for_field(&f), Coercion::Text);
        f.ty = "other".to_owned().into();
        assert_eq!(Coercion::for_field(&f), Coercion::Passthrough);
        assert_eq!(
            Coercion::Text.apply(FlowValue::Message(LfMessage::new("a"))).unwrap().to_text().unwrap(),
            "a"
        );
        assert!(matches!(Coercion::MessageLike.apply(FlowValue::Text("a".into())).unwrap(), FlowValue::Message(_)));
        assert!(matches!(Coercion::Table.apply(FlowValue::Data(Data::from_text("a"))).unwrap(), FlowValue::Table(_)));
    }

    #[test]
    fn secrets_are_redacted_everywhere() {
        let s = FlowValue::Secret(Secret::new("sk-123"));
        assert!(!format!("{s:?}").contains("sk-123"));
        assert_eq!(s.to_json(), Value::String(REDACTED.into()));
        assert!(!s.artifact().to_string().contains("sk-123"));
    }

    #[test]
    fn message_chat_and_document_mappings() {
        let m = LfMessage::new("q").with_sender("User", "Bob");
        let c = m.to_chat_message();
        assert_eq!(c.role, Role::User);
        assert_eq!(LfMessage::from_chat_message(&c).sender.as_deref(), Some("User"));
        let d = Data::from_map(serde_json::from_value(json!({"text": "t", "k": 1})).unwrap());
        let doc = d.to_document();
        assert_eq!(doc.page_content, "t");
        assert_eq!(doc.metadata["k"], 1);
        assert_eq!(Data::from_document(&doc).get_text(), "t");
    }
}
