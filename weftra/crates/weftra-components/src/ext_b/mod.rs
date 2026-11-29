//! Slice (b) components: models, embeddings, rerankers (spec 10, 1.6.2). Owner: S2.
//!
//! | Key | Display name | Backing |
//! |---|---|---|
//! | `AIMLModel`, `AIMLEmbeddings` | AI/ML API (Embeddings) | provider catalog `aiml` (`compat.rs`) |
//! | `CometAPIModel` | CometAPI | catalog `cometapi` |
//! | `EmpirioLabsModel` | EmpirioLabs AI | catalog `empiriolabs` |
//! | `Maritalk` | MariTalk | catalog `maritalk` |
//! | `NovitaModel` | Novita AI | catalog `novita` |
//! | `SambaNovaModel` | SambaNova | catalog `sambanova` |
//! | `CloudflareWorkersAIEmbeddings` | Cloudflare Workers AI Embeddings | catalog `cloudflare` (account id fills the base) |
//! | `LMStudioModel`, `LMStudioEmbeddingsComponent` | LM Studio (Embeddings) | `Preset::LmStudio` |
//! | `LiteLLMProxyModel` | LiteLLM Proxy | `Preset::LitellmProxy` |
//! | `MistalAIEmbeddings` | MistralAI Embeddings | `Preset::Mistral` |
//! | `BaiduQianfanChatModel` | Qianfan | `Preset::Generic` + Qianfan v2 base (AK is the bearer key, SK ignored) |
//! | `OrcaRouterComponent` | OrcaRouter | `Preset::Generic` + `https://api.orcarouter.ai/v1` (as in Langflow) |
//!
//! | `AmazonBedrockConverseModel` | Amazon Bedrock Converse | `nexura-bedrock` (`ibm.rs`) |
//! | `IBMwatsonxModel`, `WatsonxEmbeddingsComponent` | IBM watsonx.ai (Embeddings) | `nexura-watsonx` |
//! | `CohereRerank`, `NvidiaRerankComponent` | Cohere / NVIDIA Rerank | `nexura-cohere`, `nexura-embeddings` NIM (`utility.rs`) |
//! | `LangChainFakeEmbeddings`, `TextEmbedderComponent`, `EmbeddingSimilarityComponent` | Fake Embeddings, Text Embedder, Embedding Similarity | model registry `fake`, pure Rust |
//! | `HuggingFaceInferenceAPIEmbeddings` | Hugging Face Embeddings Inference | `nexura-embeddings` TEI / HF Inference |
//! | `NotDiamond` | Not Diamond Router | REST `modelSelect` (`routing.rs`) |
//! | `TwelveLabsTextEmbeddings`, `TwelveLabsVideoEmbeddings` | TwelveLabs embeddings | REST v1.3 `/embed`, `/embed/tasks` (verified against vendor docs) |
//!
//! Divergences: Qianfan uses one bearer key (`qianfan_ak`), `qianfan_sk` is ignored; Langflow's model-list refresh
//! buttons (OrcaRouter, watsonx, LM Studio, EmpirioLabs) are not implemented (static option lists, free-text override
//! through the stored value); `disable_streaming` of Converse forces non-streaming; TwelveLabs `max_retries` is
//! accepted but retries are off; `request_timeout` of the video model is the task polling budget in seconds.
//!
//! Every model / embedding component calls `override_chat_model` / `override_embeddings` before building a client.

mod compat;
#[allow(clippy::duplicate_mod)]
#[path = "../ext_c/http.rs"]
mod http;
mod ibm;
mod routing;
mod utility;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_templates;

use weftra_core::ComponentRegistry;

use crate::options::BuiltinOptions;

/// Register the slice's components (called by [`crate::builtin_registry`] when the `ext-b` feature is on).
pub(crate) fn register(r: &mut ComponentRegistry, opts: &BuiltinOptions) {
    for c in compat::CompatModel::all(opts) {
        r.register(c);
    }
    for k in [compat::CompatEmbeddingKind::Aiml, compat::CompatEmbeddingKind::Cloudflare, compat::CompatEmbeddingKind::LmStudio, compat::CompatEmbeddingKind::Mistral] {
        r.register(compat::CompatEmbeddings::new(opts.clone(), k));
    }
    r.register(ibm::WatsonxModel::new(opts.clone()))
        .register(ibm::WatsonxEmbeddingsComponent::new(opts.clone()))
        .register(ibm::BedrockConverseModel::new(opts.clone()))
        .register(utility::FakeEmbeddingsComponent::new(opts.clone()))
        .register(utility::TextEmbedder)
        .register(utility::EmbeddingSimilarity)
        .register(utility::HuggingFaceInferenceEmbeddings::new(opts.clone()))
        .register(utility::Reranker::new(opts.clone(), utility::RerankKind::Cohere))
        .register(utility::Reranker::new(opts.clone(), utility::RerankKind::Nvidia))
        .register(routing::NotDiamond::new(opts.clone()))
        .register(routing::TwelveLabsEmbeddings::new(opts.clone(), false))
        .register(routing::TwelveLabsEmbeddings::new(opts.clone(), true));
}
