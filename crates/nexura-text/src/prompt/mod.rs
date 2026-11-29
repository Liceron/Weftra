//! Prompt templates: f-string text templates, chat templates and few-shot templates.
//!
//! Templates use Python f-string *field* syntax restricted to plain names: `{name}` is a
//! variable and `{{` / `}}` are literal braces. Format specs, attribute access, indexing and
//! positional fields are rejected when the template is built.

use std::collections::HashMap;

mod chat;
mod few_shot;
mod fstring;
mod template;

pub use chat::{ChatMessageTemplate, ChatPromptTemplate, ChatRole, MessagesPlaceholder};
pub use few_shot::FewShotPromptTemplate;
pub use template::PromptTemplate;

/// Variable values used when formatting a template.
pub type Values = HashMap<String, String>;

/// Build a [`Values`] map from `(name, value)` pairs.
///
/// ```
/// let vars = nexura_text::prompt::values([("question", "why?"), ("tone", "terse")]);
/// assert_eq!(vars["question"], "why?");
/// ```
pub fn values<I, K, V>(pairs: I) -> Values
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    pairs.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
}
