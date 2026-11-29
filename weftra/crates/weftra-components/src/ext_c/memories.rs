//! `RedisChatMemory` and `ValkeyChatMemory`: one Redis (or Valkey) list per session, LangChain's
//! `RedisChatMessageHistory` layout (key `<key_prefix><session_id>`, `LPUSH` of `{"type": "human" | "ai" | "system",
//! "data": {"content": ..., "type": ..., "additional_kwargs": {}}}`, read back with `LRANGE 0 -1` reversed), so lists written by
//! Langflow stay readable. The handle is a `Memory`: a fixed `session_id` input wins over the session of the reader.
//!
//! Not implemented: `CassandraChatMemory` and `AstraDBChatMemory` (`nexura-cassandra` / `nexura-astra` expose vector
//! stores only, no raw row or document API for a message table), `mem0_chat_memory` (the memory object of the Mem0 SDK has
//! no equivalent in the `Memory` trait).

use std::sync::Arc;

use async_trait::async_trait;
use weftra_core::value::{LfMessage, Memory};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

/// The list operations the memory needs (a Redis client in production, a vector in tests).
#[async_trait]
pub(crate) trait ListStore: Send + Sync {
    /// Push `value` at the head of the list `key`.
    async fn lpush(&self, key: &str, value: String) -> Result<(), ComponentError>;
    /// The whole list, head first.
    async fn range_all(&self, key: &str) -> Result<Vec<String>, ComponentError>;
}

/// A chat history over a [`ListStore`].
pub(crate) struct ListMemory {
    store: Arc<dyn ListStore>,
    key_prefix: String,
    session: Option<String>,
}

impl ListMemory {
    pub(crate) fn new(store: Arc<dyn ListStore>, key_prefix: String, session: Option<String>) -> Self {
        Self { store, key_prefix, session }
    }

    fn key(&self, session: &str) -> String {
        format!("{}{}", self.key_prefix, self.session.as_deref().unwrap_or(session))
    }
}

fn to_langchain(m: &LfMessage) -> Value {
    let ty = match m.sender.as_deref() {
        Some("User") => "human",
        Some("System") => "system",
        _ => "ai",
    };
    json!({"type": ty, "data": {"content": m.text, "additional_kwargs": {}, "response_metadata": {}, "type": ty, "name": m.sender_name, "id": m.id}})
}

fn from_langchain(v: &Value, session: &str) -> Option<LfMessage> {
    let ty = v["type"].as_str().or_else(|| v["data"]["type"].as_str())?;
    let content = match &v["data"]["content"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let (sender, name) = match ty {
        "human" => (SENDER_USER, v["data"]["name"].as_str().unwrap_or(SENDER_NAME_USER)),
        "system" => ("System", v["data"]["name"].as_str().unwrap_or("System")),
        _ => (SENDER_AI, v["data"]["name"].as_str().unwrap_or(SENDER_NAME_AI)),
    };
    let mut m = LfMessage::new(content).with_sender(sender, name);
    m.session_id = Some(session.to_owned());
    m.id = v["data"]["id"].as_str().map(str::to_owned);
    Some(m)
}

#[async_trait]
impl Memory for ListMemory {
    async fn messages(&self, session_id: &str, limit: Option<usize>) -> Result<Vec<LfMessage>, ComponentError> {
        let session = self.session.as_deref().unwrap_or(session_id);
        let mut raw = self.store.range_all(&self.key(session_id)).await?;
        raw.reverse();
        let all: Vec<LfMessage> = raw.iter().filter_map(|s| serde_json::from_str::<Value>(s).ok()).filter_map(|v| from_langchain(&v, session)).collect();
        Ok(match limit {
            Some(n) if all.len() > n => all[all.len() - n..].to_vec(),
            _ => all,
        })
    }

    async fn add(&self, session_id: &str, message: LfMessage) -> Result<(), ComponentError> {
        self.store.lpush(&self.key(session_id), to_langchain(&message).to_string()).await
    }
}

#[cfg(feature = "redis")]
struct RedisList {
    url: String,
}

#[cfg(feature = "redis")]
impl RedisList {
    async fn connection(&self) -> Result<redis::aio::MultiplexedConnection, ComponentError> {
        // the error text of the redis client can echo the connection string: replace it by a fixed message
        let client = redis::Client::open(self.url.as_str()).map_err(|_| ComponentError::build("invalid Redis connection settings"))?;
        client.get_multiplexed_async_connection().await.map_err(|_| ComponentError::build("could not connect to the Redis server"))
    }
}

#[cfg(feature = "redis")]
#[async_trait]
impl ListStore for RedisList {
    async fn lpush(&self, key: &str, value: String) -> Result<(), ComponentError> {
        let mut c = self.connection().await?;
        redis::cmd("LPUSH").arg(key).arg(value).query_async::<i64>(&mut c).await.map(|_| ()).map_err(|_| ComponentError::build("Redis LPUSH failed"))
    }
    async fn range_all(&self, key: &str) -> Result<Vec<String>, ComponentError> {
        let mut c = self.connection().await?;
        redis::cmd("LRANGE").arg(key).arg(0).arg(-1).query_async::<Vec<String>>(&mut c).await.map_err(|_| ComponentError::build("Redis LRANGE failed"))
    }
}

/// Percent-encode a userinfo part.
fn encode_userinfo(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20")
}

/// `redis://[user[:password]@]host:port/db` from the component fields (`database` is the db number).
pub(crate) fn connection_url(host: &str, port: i64, database: &str, username: Option<&str>, password: Option<&str>) -> String {
    let auth = match (username, password) {
        (Some(u), Some(p)) => format!("{}:{}@", encode_userinfo(u), encode_userinfo(p)),
        (None, Some(p)) => format!(":{}@", encode_userinfo(p)),
        (Some(u), None) => format!("{}@", encode_userinfo(u)),
        (None, None) => String::new(),
    };
    format!("redis://{auth}{host}:{port}/{}", if database.is_empty() { "0" } else { database })
}

/// Redis or Valkey chat memory.
pub struct ListChatMemory {
    opts: BuiltinOptions,
    valkey: bool,
}

impl ListChatMemory {
    /// `RedisChatMemory` (`valkey == false`) or `ValkeyChatMemory`.
    pub fn new(opts: BuiltinOptions, valkey: bool) -> Self {
        Self { opts, valkey }
    }
}

#[async_trait]
impl Component for ListChatMemory {
    fn template(&self) -> ComponentTemplate {
        let (key, display, desc, icon, cat) = if self.valkey {
            ("ValkeyChatMemory", "Valkey Chat Memory", "Retrieves and store chat messages from Valkey.", "Valkey", "valkey")
        } else {
            ("RedisChatMemory", "Redis Chat Memory", "Retrieves and store chat messages from Redis.", "Redis", "redis")
        };
        let name = if self.valkey { "Valkey" } else { "Redis" };
        ComponentTemplate::new(key, display, cat)
            .icon(icon)
            .description(desc)
            .input(InputSpec::str("host", "hostname").required().value(json!("localhost")).info("IP address or hostname."))
            .input(InputSpec::int("port", "port").required().value(json!(6379)).info(&format!("{name} Port Number.")))
            .input(InputSpec::str("database", "database").required().value(json!("0")).info(&format!("{name} database.")))
            .input(InputSpec::message_text("username", "Username").value(json!("")).advanced().info(&format!("The {name} user name.")))
            .input(InputSpec::secret("password", &format!("{name} Password")).value(json!("")).advanced().info("The password for username."))
            .input(InputSpec::str("key_prefix", "Key prefix").advanced().info("Key prefix."))
            .input(InputSpec::message_text("session_id", "Session ID").advanced().info("Session ID for the message."))
            .output(OutputDef::new("memory", "Memory", &["Memory"]).method("build_message_history"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let host = opt(ctx, "host")?.unwrap_or_else(|| "localhost".to_owned());
        if self.opts.network.block_private_hosts && crate::data::host_is_private(&host) {
            return Err(ComponentError::build(format!("Connections to private or local host '{host}' are blocked")));
        }
        let port = int_or(ctx, "port", 6379)?;
        let url = connection_url(&host, port, &opt(ctx, "database")?.unwrap_or_default(), opt(ctx, "username")?.as_deref(), secret_opt(ctx, "password").as_deref());
        let prefix = opt(ctx, "key_prefix")?.unwrap_or_else(|| "message_store:".to_owned());
        let session = opt(ctx, "session_id")?;
        let store = list_store(url)?;
        Ok(FlowValue::Memory(Arc::new(ListMemory::new(store, prefix, session))))
    }
}

#[cfg(feature = "redis")]
fn list_store(url: String) -> Result<Arc<dyn ListStore>, ComponentError> {
    Ok(Arc::new(RedisList { url }))
}

#[cfg(not(feature = "redis"))]
fn list_store(_url: String) -> Result<Arc<dyn ListStore>, ComponentError> {
    Err(ComponentError::build("Redis support is not compiled in (enable the `redis` feature)"))
}

/// Register the chat memories.
pub(crate) fn register(r: &mut weftra_core::ComponentRegistry, opts: &BuiltinOptions) {
    r.register(ListChatMemory::new(opts.clone(), false)).register(ListChatMemory::new(opts.clone(), true));
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Fake(Mutex<HashMap<String, Vec<String>>>);

    #[async_trait]
    impl ListStore for Fake {
        async fn lpush(&self, key: &str, value: String) -> Result<(), ComponentError> {
            self.0.lock().entry(key.to_owned()).or_default().insert(0, value);
            Ok(())
        }
        async fn range_all(&self, key: &str) -> Result<Vec<String>, ComponentError> {
            Ok(self.0.lock().get(key).cloned().unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn messages_round_trip_in_langchain_layout_oldest_first() {
        let fake = Arc::new(Fake::default());
        let mem = ListMemory::new(fake.clone(), "message_store:".into(), None);
        mem.add("s1", LfMessage::new("hello").with_sender("User", "User")).await.unwrap();
        mem.add("s1", LfMessage::new("hi there").with_sender("Machine", "AI")).await.unwrap();
        mem.add("s2", LfMessage::new("other session").with_sender("User", "User")).await.unwrap();
        let got = mem.messages("s1", None).await.unwrap();
        assert_eq!(got.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["hello", "hi there"]);
        assert_eq!(got[0].sender.as_deref(), Some("User"));
        assert_eq!(got[1].sender.as_deref(), Some("Machine"));
        assert_eq!(mem.messages("s1", Some(1)).await.unwrap()[0].text, "hi there");
        // LangChain layout under key_prefix + session id, newest first
        let raw = fake.0.lock().get("message_store:s1").cloned().unwrap();
        let newest: Value = serde_json::from_str(&raw[0]).unwrap();
        assert_eq!(newest["type"], "ai");
        assert_eq!(newest["data"]["content"], "hi there");
        // a fixed session id wins over the reader's session
        let fixed = ListMemory::new(fake.clone(), "message_store:".into(), Some("s2".into()));
        assert_eq!(fixed.messages("anything", None).await.unwrap()[0].text, "other session");
    }

    #[test]
    fn connection_url_encodes_credentials() {
        assert_eq!(connection_url("h", 6380, "2", Some("us er"), Some("p@ss:w/d")), "redis://us%20er:p%40ss%3Aw%2Fd@h:6380/2");
        assert_eq!(connection_url("h", 6379, "", None, None), "redis://h:6379/0");
        assert_eq!(connection_url("h", 6379, "1", None, Some("pw")), "redis://:pw@h:6379/1");
    }

    #[tokio::test]
    async fn private_hosts_are_blocked_and_the_password_never_appears_in_errors() {
        let reg = crate::builtin_registry(BuiltinOptions::default());
        let mut inp = indexmap::IndexMap::new();
        inp.insert("host".to_owned(), FlowValue::Text("127.0.0.1".into()));
        inp.insert("password".to_owned(), FlowValue::Secret(weftra_core::value::Secret::new("top-secret-pw")));
        let ctx = ComponentContext::standalone("RedisChatMemory-1", inp);
        let e = reg.get("RedisChatMemory").unwrap().run_output("memory", &ctx).await.err().unwrap().to_string();
        assert!(e.contains("blocked") && !e.contains("top-secret-pw"), "{e}");
        // allowed hosts: the handle builds lazily (no connection yet)
        let reg = crate::builtin_registry(BuiltinOptions::default().allow_private_hosts(true));
        let mut inp = indexmap::IndexMap::new();
        inp.insert("host".to_owned(), FlowValue::Text("127.0.0.1".into()));
        inp.insert("port".to_owned(), FlowValue::Number(1.into()));
        inp.insert("password".to_owned(), FlowValue::Secret(weftra_core::value::Secret::new("top-secret-pw")));
        let ctx = ComponentContext::standalone("ValkeyChatMemory-1", inp);
        let FlowValue::Memory(m) = reg.get("ValkeyChatMemory").unwrap().run_output("memory", &ctx).await.unwrap() else { panic!() };
        let e = m.messages("s", None).await.err().unwrap().to_string();
        assert!(!e.contains("top-secret-pw") && !e.contains("127.0.0.1:1"), "{e}");
    }
}
