//! # nexura-watsonx
//!
//! IBM watsonx.ai client: [`WatsonxChat`] (`/ml/v1/text/chat` and `chat_stream` SSE, tools) and
//! [`WatsonxEmbeddings`] (`/ml/v1/text/embeddings`), with IAM API-key exchange (cached and refreshed,
//! one exchange under concurrency), pre-issued bearer tokens and Cloud Pak `ZenApiKey`. No SDK; all HTTP
//! goes through [`nexura_core::http::HttpTransport`].
//!
//! ```no_run
//! use nexura_core::prelude::*;
//! use nexura_watsonx::WatsonxChat;
//!
//! # async fn demo() -> nexura_core::Result<()> {
//! let model = WatsonxChat::from_env("ibm/granite-3-8b-instruct")?; // WATSONX_API_KEY, WATSONX_URL, WATSONX_PROJECT_ID
//! let resp = model.generate(GenerationRequest::new(vec![Message::user("hi")]), &ExecutionContext::new()).await?;
//! println!("{}", resp.message.text());
//! # Ok(()) }
//! ```

mod chat;
mod config;
mod embed;
mod error;

#[cfg(test)]
mod tests;

pub use chat::{parse_usage, WatsonxChat, REASONING_KEY};
pub use config::{Clock, WatsonxAuth, WatsonxConfig, WatsonxConfigBuilder, DEFAULT_API_VERSION, DEFAULT_IAM_URL, TOKEN_REFRESH_BUFFER};
pub use embed::{WatsonxEmbeddings, DEFAULT_BATCH, DEFAULT_MAX_CONCURRENCY};
pub use error::{from_http_error, PROVIDER};
