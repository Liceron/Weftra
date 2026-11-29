//! Dedicated embedding and rerank providers.
//!
//! Embeddings implement [`nexura_core::EmbeddingModel`] and rerankers implement
//! [`nexura_core::RerankModel`]. Providers: Voyage AI ([`voyage`]), Jina AI ([`jina`]), Infinity
//! ([`infinity`]), Hugging Face TEI and the HF Inference API ([`tei`]), NVIDIA NIM ([`nvidia`]) and the
//! rerank-only Together AI ([`together`]) and DeepInfra ([`deepinfra`]).
//!
//! OpenAI-compatible embedding hosts (Mistral, Fireworks, Together, Nebius, ...) are intentionally
//! not duplicated here; use the OpenAI-compatible provider presets for those.

pub mod common;
pub mod deepinfra;
pub mod infinity;
pub mod jina;
pub mod nvidia;
pub mod tei;
pub mod together;
pub mod voyage;

pub use common::{join_route, map_http_error, ApiConfig, ApiConfigBuilder, KeyPolicy, ProviderSpec};
pub use deepinfra::{DeepInfraConfig, DeepInfraRerank};
pub use infinity::{InfinityConfig, InfinityEmbeddings, InfinityRerank};
pub use jina::{JinaConfig, JinaEmbeddings, JinaRerank};
pub use nvidia::{NimConfig, NimEmbeddings, NimRerank, NimRerankRoute};
pub use tei::{HfInferenceConfig, HfInferenceEmbeddings, TeiConfig, TeiEmbeddings, TeiRerank};
pub use together::{TogetherConfig, TogetherRerank};
pub use voyage::{VoyageConfig, VoyageEmbeddings, VoyageRerank};
