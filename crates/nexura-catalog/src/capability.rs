//! Capability queries with LiteLLM's three-valued `supports_factory` semantics.

use crate::catalog::Catalog;

/// A capability flag stored in the catalogue as `supports_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// `supports_function_calling`
    FunctionCalling,
    /// `supports_parallel_function_calling`
    ParallelFunctionCalling,
    /// `supports_vision`
    Vision,
    /// `supports_response_schema`
    ResponseSchema,
    /// `supports_reasoning`
    Reasoning,
    /// `supports_prompt_caching`
    PromptCaching,
    /// `supports_pdf_input`
    PdfInput,
    /// `supports_audio_input`
    AudioInput,
    /// `supports_audio_output`
    AudioOutput,
    /// `supports_video_input`
    VideoInput,
    /// `supports_web_search`
    WebSearch,
    /// `supports_system_messages`
    SystemMessages,
    /// `supports_tool_choice`
    ToolChoice,
    /// `supports_embedding_image_input`
    EmbeddingImageInput,
    /// `supports_computer_use`
    ComputerUse,
    /// `supports_assistant_prefill`
    AssistantPrefill,
}

impl Capability {
    /// The catalogue key for this capability.
    pub fn key(self) -> &'static str {
        match self {
            Capability::FunctionCalling => "supports_function_calling",
            Capability::ParallelFunctionCalling => "supports_parallel_function_calling",
            Capability::Vision => "supports_vision",
            Capability::ResponseSchema => "supports_response_schema",
            Capability::Reasoning => "supports_reasoning",
            Capability::PromptCaching => "supports_prompt_caching",
            Capability::PdfInput => "supports_pdf_input",
            Capability::AudioInput => "supports_audio_input",
            Capability::AudioOutput => "supports_audio_output",
            Capability::VideoInput => "supports_video_input",
            Capability::WebSearch => "supports_web_search",
            Capability::SystemMessages => "supports_system_messages",
            Capability::ToolChoice => "supports_tool_choice",
            Capability::EmbeddingImageInput => "supports_embedding_image_input",
            Capability::ComputerUse => "supports_computer_use",
            Capability::AssistantPrefill => "supports_assistant_prefill",
        }
    }
}

impl Catalog {
    /// Three-valued capability: `Some(true)`, `Some(false)` (explicitly unsupported) or `None`
    /// (unknown: no row, or the row does not say).
    ///
    /// Follows `supports_factory`: the resolved row's explicit value wins (an explicit `false` is
    /// never overridden); if the row does not carry the key, the bare-name row for the same model
    /// is consulted (provider-prefixed rows often omit flags the bare row has) and a `true` there
    /// counts. LiteLLM's last step, a provider config's static `provider_info`, has no equivalent
    /// here.
    pub fn capability_by_key(&self, model: &str, provider: Option<&str>, key: &str) -> Option<bool> {
        let (found_key, row) = self.lookup(model, provider)?;
        match row.flag_by_key(key) {
            Some(v) => Some(v),
            None => self.bare_row(model, provider, found_key).and_then(|r| r.flag_by_key(key)).filter(|v| *v),
        }
    }

    fn bare_row(&self, model: &str, provider: Option<&str>, found_key: &str) -> Option<&crate::row::ModelRow> {
        let (cands, _) = crate::lookup::candidates(model, provider);
        // candidates 0 and 1 carry provider prefixes or the raw string; the split/stripped bare
        // names come later. Take the first candidate without a '/' that differs from the found key.
        cands.iter().filter(|c| !c.contains('/') && !c.eq_ignore_ascii_case(found_key)).find_map(|c| self.get(c))
    }

    /// [`capability_by_key`](Self::capability_by_key) for a typed [`Capability`].
    pub fn capability(&self, model: &str, provider: Option<&str>, cap: Capability) -> Option<bool> {
        self.capability_by_key(model, provider, cap.key())
    }

    /// `supports_*` as a boolean: true only when the catalogue says true.
    pub fn supports(&self, model: &str, provider: Option<&str>, cap: Capability) -> bool {
        self.capability(model, provider, cap) == Some(true)
    }

    /// Whether the model supports function calling.
    pub fn supports_function_calling(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::FunctionCalling)
    }
    /// Whether the model supports parallel tool calls.
    pub fn supports_parallel_function_calling(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::ParallelFunctionCalling)
    }
    /// Whether the model accepts image input.
    pub fn supports_vision(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::Vision)
    }
    /// Whether the model supports JSON-schema structured output.
    pub fn supports_response_schema(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::ResponseSchema)
    }
    /// Whether the model is a reasoning model.
    pub fn supports_reasoning(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::Reasoning)
    }
    /// Whether the model supports prompt caching.
    pub fn supports_prompt_caching(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::PromptCaching)
    }
    /// Whether the model accepts PDF input.
    pub fn supports_pdf_input(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::PdfInput)
    }
    /// Whether the model accepts audio input.
    pub fn supports_audio_input(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::AudioInput)
    }
    /// Whether the model can produce audio output.
    pub fn supports_audio_output(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::AudioOutput)
    }
    /// Whether the model supports web search.
    pub fn supports_web_search(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::WebSearch)
    }
    /// Whether the model accepts system messages.
    pub fn supports_system_messages(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::SystemMessages)
    }
    /// Whether the model supports the `tool_choice` parameter.
    pub fn supports_tool_choice(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::ToolChoice)
    }
    /// Whether the embedding model accepts images.
    pub fn supports_embedding_image_input(&self, model: &str, provider: Option<&str>) -> bool {
        self.supports(model, provider, Capability::EmbeddingImageInput)
    }

    /// Maximum completion tokens: `max_output_tokens`, else the legacy `max_tokens`
    /// (LiteLLM's `get_max_tokens`). `None` for unknown models or rows without either.
    pub fn get_max_tokens(&self, model: &str, provider: Option<&str>) -> Option<u64> {
        let (_, row) = self.lookup(model, provider)?;
        row.max_output_tokens.or(row.max_tokens)
    }
}
