# nexura-embeddings

Dedicated embedding and rerank providers. Embedders implement `nexura_core::EmbeddingModel`
(with `EmbedPurpose::{Query, Document}`), rerankers implement `nexura_core::RerankModel`
(results are normalized: best first, `top_n` applied, original indices, documents echoed on request).
All network I/O goes through `nexura_core::http::HttpTransport`, so everything is testable with `MockTransport`.

OpenAI-compatible embedding hosts (Mistral, Fireworks, Together, Nebius, ...) are not duplicated here.

## Example

```rust,no_run
use nexura_core::prelude::*;
use nexura_embeddings::{VoyageEmbeddings, VoyageRerank};

# async fn demo() -> nexura_core::Result<()> {
let ctx = ExecutionContext::new();
let embedder = VoyageEmbeddings::from_env("voyage-3.5")?.with_output_dimension(512); // VOYAGE_API_KEY
let docs = embedder.embed(&["alpha".into(), "beta".into()], EmbedPurpose::Document, &ctx).await?;
let q = embedder.embed_query("which is first?", &ctx).await?;
let rr = VoyageRerank::from_env("rerank-2")?;
let hits = rr.rerank(RerankRequest::new("which is first?", vec!["alpha".into(), "beta".into()]).with_top_n(1), &ctx).await?;
# let _ = (docs, q, hits); Ok(()) }
```

Each provider has a `XxxConfig::builder(model)` returning an `ApiConfigBuilder` (`.api_key()`, `.base_url()`,
`.timeout()`, `.extra_header()`, `.transport()`, `.no_env()`), then `XxxEmbeddings::new(cfg)` / `XxxRerank::new(cfg)`
or `::from_env(model)`.

## Providers

| module | embeddings | rerank | endpoint(s) | env (key / base) |
|---|---|---|---|---|
| `voyage` | `VoyageEmbeddings` | `VoyageRerank` | `{base}/embeddings`, `{base}/rerank` (base `https://api.voyageai.com/v1`; `al-` keys use `https://ai.mongodb.com/v1`) | `VOYAGE_API_KEY`, `VOYAGE_AI_API_KEY`, `VOYAGE_AI_TOKEN` / `VOYAGE_API_BASE` |
| `jina` | `JinaEmbeddings` | `JinaRerank` | `{base}/embeddings`, `{base}/rerank` (`https://api.jina.ai/v1`) | `JINA_AI_API_KEY`, `JINA_API_KEY`, `JINA_AI_TOKEN` / `JINA_AI_API_BASE` |
| `infinity` | `InfinityEmbeddings` | `InfinityRerank` | `{base}/embeddings`, `{base}/rerank` (base required) | `INFINITY_API_KEY` (optional) / `INFINITY_API_BASE` |
| `tei` | `TeiEmbeddings` | `TeiRerank` | `{base}/embed`, `{base}/rerank` (base required) | `TEI_API_KEY` (optional) / `TEI_API_BASE`, `HF_API_BASE`, `HUGGINGFACE_API_BASE` |
| `tei` | `HfInferenceEmbeddings` | - | `{base}/pipeline/feature-extraction/{model}` (`https://router.huggingface.co/hf-inference`) | `HUGGINGFACE_API_KEY`, `HF_TOKEN`, `HF_API_KEY` / `HF_INFERENCE_API_BASE` |
| `nvidia` | `NimEmbeddings` | `NimRerank` | `https://integrate.api.nvidia.com/v1/embeddings`; rerank `https://ai.api.nvidia.com/v1/retrieval/{model}/reranking` or `{base}/v1/ranking` (self-hosted) | `NVIDIA_NIM_API_KEY` / `NVIDIA_NIM_API_BASE` |
| `together` | - | `TogetherRerank` | `https://api.together.ai/v1/rerank` | `TOGETHER_API_KEY` (+3 aliases) / `TOGETHER_AI_API_BASE` |
| `deepinfra` | - | `DeepInfraRerank` | `https://api.deepinfra.com/v1/inference/{model}` | `DEEPINFRA_API_KEY` / `DEEPINFRA_API_BASE` |

Behaviour common to all: batching by `with_batch_size` with order preserved; `dimensions()` only when configured;
usage only when the provider reports it (`is_complete = false` if only some batches reported); HTTP errors map to
typed `NexuraError`s with the API key redacted; rerank lists above a provider's per-call limit (Voyage 1000, NIM 512,
TEI configurable) are split and merged; `return_documents` is filled client-side so it is never sent.

Purpose mapping: Voyage `input_type` query/document; Jina `task` `retrieval.query`/`retrieval.passage`
(`without_task()` for models lacking tasks; `late_chunking` keeps one request); NIM `input_type` `query`/`passage`
(`without_input_type()` available); TEI optional `prompt_name` per purpose; Infinity and HF Inference API have none.

## Verified vs not

Wire formats are asserted (exact URL, headers, JSON body) with `MockTransport` for every provider and purpose;
`cargo test -p nexura-embeddings` (38 tests) and clippy pass. No live calls were made.

Confirmed against vendor docs: Voyage embeddings and rerank, NVIDIA embeddings and rerank, TEI OpenAPI
(`/embed`, `/rerank`), Together rerank, DeepInfra rerank (docs page example). Partly confirmed: Jina (embeddings
fields and task values from jina.ai; the rerank and `dimensions` shapes come from the redoc field list plus the
LiteLLM reference). Reference-derived only: Infinity (docs site not readable), HF Inference API route,
NIM `/v1/ranking`, Voyage `al-` host. Default batch sizes for Jina (128), Infinity (64), NIM (50) and TEI (32) are
conservative defaults, not documented limits. Only float embeddings are supported (Voyage `output_dtype` float,
no base64 / quantized outputs). HF Inference API supports pooled output only.
