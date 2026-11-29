//! Text splitters, document loaders and prompt templates.
//!
//! The LangChain `text-splitters`, `document_loaders` and `prompts` equivalents for Nexura.
//! Everything here is pure Rust with no network access and no PDF or HTML parsing crates.
//!
//! * [`splitter`]: [`TextSplitter`](splitter::TextSplitter) implementations.
//! * [`loader`]: [`DocumentLoader`](loader::DocumentLoader) implementations for local files.
//! * [`prompt`]: f-string [`PromptTemplate`](prompt::PromptTemplate), chat and few-shot templates.
//!
//! ```
//! # fn run() -> nexura_text::Result<()> {
//! use nexura_text::prompt::values;
//! use nexura_text::{ChatPromptTemplate, RecursiveCharacterTextSplitter, TextSplitter};
//!
//! let splitter = RecursiveCharacterTextSplitter::new().with_chunk_size(200).with_chunk_overlap(20);
//! let chunks = splitter.split_text("First paragraph.\n\nSecond paragraph.")?;
//!
//! let chat = ChatPromptTemplate::from_messages([
//!     ("system", "Answer using only the context."),
//!     ("human", "Context: {context}\n\nQuestion: {question}"),
//! ])?;
//! let messages = chat.format(
//!     &values([("context", chunks.join("\n")), ("question", "What is in paragraph two?".to_string())]),
//!     &Default::default(),
//! )?;
//! assert_eq!(messages.len(), 2);
//! # Ok(())
//! # }
//! # run().unwrap();
//! ```

pub mod loader;
pub mod prompt;
pub mod splitter;

pub use loader::{
    CsvLoader, DirectoryLoader, DocumentLoader, HtmlTextLoader, JsonLinesLoader, JsonLoader, MarkdownLoader, TextLoader,
};
pub use nexura_core::{Document, NexuraError, Result};
pub use prompt::{
    ChatMessageTemplate, ChatPromptTemplate, ChatRole, FewShotPromptTemplate, MessagesPlaceholder, PromptTemplate,
};
pub use splitter::{
    CharacterTextSplitter, KeepSeparator, Language, LengthFunction, MarkdownHeaderTextSplitter,
    RecursiveCharacterTextSplitter, SentenceSplitter, SplitterConfig, TextSplitter, TokenTextSplitter,
};
