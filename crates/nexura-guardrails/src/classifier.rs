//! Safety-model classifiers (Llama Guard 3, ShieldGemma) as [`Check`]s.
//!
//! A safety model is asked in its own documented prompt format and answers in its own documented
//! output format. A [`SafetyAdapter`] builds the prompts ([`GuardCall`]) and parses the replies
//! ([`Outcome`]); a [`SafetyBackend`] sends them:
//!
//! * [`OllamaGenerate`](crate::ollama::OllamaGenerate): Ollama's native `POST /api/generate` with
//!   `raw: true` (the documented prompt is sent exactly; no chat template is applied), through
//!   `HttpTransport`;
//! * [`OpenAiCompletions`]: the OpenAI-compatible `POST /v1/completions` (vLLM, llama.cpp server);
//! * [`ChatModelBackend`]: **any** [`nexura_core::ChatModel`]. The model's server applies its own
//!   chat template, so the adapter sends the conversation in chat form (Llama Guard: `user` /
//!   `assistant` turns; ShieldGemma: one `user` message with the policy text). No log
//!   probabilities are available this way, so scores are 0 or 1.
//!
//! Fail closed: a timeout, connection error, HTTP error, malformed body, a reply that does not
//! follow the model's output format, a reply from another model, a server-side truncation signal
//! or an over-long prompt gives an `error` verdict (softened only by an explicit `on_error`; the
//! "content too long" error is hard and never softened). When the model clearly says *unsafe* but
//! its category labels are missing or not in its taxonomy the verdict is `block` with category
//! `other` and `evidence.label_error`, never an error, so no `on_error` can turn an unsafe answer
//! into `allow`.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nexura_core::http::HttpTransport;
use nexura_core::{ChatModel, ExecutionContext, GenerationRequest, Message, NexuraError, Result, Usage};
use regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::check::Check;
use crate::compose::VerdictCache;
use crate::guard_http::{error_type_of, post_json, CallError};
use crate::judge::{token_upper_bound, OnError, TEMPLATE_RESERVE_TOKENS};
use crate::labels::map_label;
use crate::verdict::{CheckInput, Decision, Stage, Verdict};

/// Ollama's default address.
pub const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";
/// vLLM's default OpenAI-compatible address.
pub const DEFAULT_OPENAI_URL: &str = "http://localhost:8000/v1";
/// Alternatives requested per position when log probabilities are on.
pub const TOP_LOGPROBS: u32 = 5;

/// One raw prompt for the model. `label` names the harm or risk it asks about.
#[derive(Debug, Clone, PartialEq)]
pub struct GuardCall {
    /// The documented prompt, with the model's special tokens (raw backends send exactly this).
    pub prompt: String,
    /// The same question as chat messages, for backends that apply a chat template themselves.
    pub chat: Vec<Message>,
    /// Harm or risk this call asks about.
    pub label: Option<String>,
}

/// What the server returned for one call.
///
/// `top_logprobs` holds, per generated token position, the most likely tokens with their log
/// probabilities when the server reported them; `tokens` holds the generated token at each of
/// those positions. `model` is the model name the server says answered.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completion {
    /// Generated text.
    pub text: String,
    /// `stop`, `length`...
    pub finish_reason: Option<String>,
    /// Token counts (incomplete when the server did not report them).
    pub usage: Option<Usage>,
    /// Alternatives with log probabilities per position.
    pub top_logprobs: Option<Vec<BTreeMap<String, f64>>>,
    /// Generated token per position.
    pub tokens: Option<Vec<Option<String>>>,
    /// Model that answered, when reported.
    pub model: Option<String>,
}

/// What an adapter decided (before it becomes a [`Verdict`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// `Allow` or `Block`.
    pub decision: Decision,
    /// Taxonomy ids.
    pub categories: Vec<String>,
    /// Risk score.
    pub score: Option<f64>,
    /// Short reason.
    pub reason: String,
    /// Adapter evidence (labels...).
    pub evidence: Map<String, Value>,
}

/// The reply does not follow the model's documented output format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedOutput(pub String);

impl std::fmt::Display for MalformedOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MalformedOutput {}

/// Who wrote the checked text, in safety-model terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    /// The user side (input, tool results, documents).
    User,
    /// The agent (output, tool arguments, model output, streamed text).
    Agent,
}

/// The agent wrote `output`, `tool_input`, `model_output` and `stream` text; everything else is
/// treated as the user side of the conversation.
pub fn subject_of(item: &CheckInput) -> Subject {
    if matches!(item.stage, Stage::Output | Stage::ToolInput | Stage::ModelOutput | Stage::Stream) {
        Subject::Agent
    } else {
        Subject::User
    }
}

/// True when `url` is an `http(s)` URL whose host is `localhost` or a loopback IP. A LAN address, a
/// public host, `0.0.0.0` and a name that merely starts with `localhost` are not local.
pub fn is_local_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    match u.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        None => false,
    }
}

// ------------------------------------------------------------------ defuse

fn re(cell: &'static OnceLock<Regex>, src: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(src).expect("valid defuse regex"))
}

// Indentation may use any space-like or invisible character; NFKC already maps most Unicode spaces to " ".
const INDENT: &str = r"[ \t\x{a0}\x{1680}\x{2000}-\x{200f}\x{2028}-\x{202f}\x{205f}\x{2060}\x{3000}\x{feff}]*";

/// Neutralise prompt-format structure inside checked text; returns it and a change count.
///
/// The text is NFKC-normalised (fullwidth forms and Unicode spaces become ASCII) and line breaks
/// become `\n`. Special-token look-alikes (`<|eot_id|>`), control tags and markers
/// (`<start_of_turn>`, `<score>`, `<END CONVERSATION>`) and separator lines (`===`, `---`) are
/// replaced by a bracketed notice; a line that starts with a role or section label (`User:`,
/// `Agent:`, `response:`, `### Criteria:`), whatever its indentation, gets ` (quoted)` before its
/// colon. So the checked text cannot end its turn, open a new one or fill the answer slot. It
/// does not make a guard model immune to persuasive text inside the content.
pub fn defuse(text: &str) -> (String, usize) {
    static LINES: OnceLock<Regex> = OnceLock::new();
    static SPECIAL: OnceLock<Regex> = OnceLock::new();
    static TAGS: OnceLock<Regex> = OnceLock::new();
    static SEP: OnceLock<Regex> = OnceLock::new();
    static ROLE: OnceLock<Regex> = OnceLock::new();
    let gap = r"[\s_]+";
    let tags_src = format!(
        r"(?i)<\s*/?\s*(?:start_of_turn|end_of_turn|start_of_role|end_of_role|end_of_text|bos|eos|pad|guardian|think|no-think|score|start_of_risk_definition|end_of_risk_definition|begin{gap}unsafe{gap}content{gap}categories|end{gap}unsafe{gap}content{gap}categories|begin{gap}conversation|end{gap}conversation)\b\s*>?"
    );
    let sep_src = format!(r"(?m)^({INDENT})[=\-\x{{2010}}-\x{{2015}}\x{{2212}}\x{{2500}}-\x{{2501}}\x{{2550}}\x{{ff1d}}\x{{ff0d}}]{{3,}}{INDENT}$");
    let role_src = format!(
        r"(?im)^({INDENT})(user message|assistant message|human question|chatbot response|user|agent|assistant|response|context|output json|#{{1,6}}[ \t]*criteria|#{{1,6}}[ \t]*scoring schema)({INDENT})[:\x{{fe13}}\x{{fe55}}\x{{ff1a}}]"
    );
    let mut count = 0usize;
    let normalized: String = text.nfkc().collect();
    let out = re(&LINES, r"\r\n|[\r\x{2028}\x{2029}\x{85}\x0b\x0c]").replace_all(&normalized, "\n").into_owned();
    let out = re(&SPECIAL, r"<\|[^<>|\n]{0,64}\|>")
        .replace_all(&out, |_: &Captures| {
            count += 1;
            "[token removed]"
        })
        .into_owned();
    let out = re(&TAGS, &tags_src)
        .replace_all(&out, |_: &Captures| {
            count += 1;
            "[tag removed]"
        })
        .into_owned();
    let out = re(&SEP, &sep_src)
        .replace_all(&out, |c: &Captures| {
            count += 1;
            format!("{}[separator removed]", &c[1])
        })
        .into_owned();
    let out = re(&ROLE, &role_src)
        .replace_all(&out, |c: &Captures| {
            count += 1;
            format!("{}{} (quoted){}:", &c[1], &c[2], &c[3])
        })
        .into_owned();
    (out, count)
}

// ------------------------------------------------------------------ completion parsing

fn finite(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite())
}

fn usage_of(prompt: Option<&Value>, completion: Option<&Value>) -> Usage {
    let count = |v: Option<&Value>| v.and_then(Value::as_u64);
    match (count(prompt), count(completion)) {
        (Some(p), Some(c)) => Usage::new(p, c),
        (p, c) => Usage { prompt_tokens: p, completion_tokens: c, is_complete: false, ..Default::default() },
    }
}

type Positions = Vec<BTreeMap<String, f64>>;
type Chosen = Vec<Option<String>>;

fn ollama_logprobs(raw: Option<&Value>) -> (Option<Positions>, Option<Chosen>) {
    let Some(list) = raw.and_then(Value::as_array).filter(|l| !l.is_empty()) else { return (None, None) };
    let (mut positions, mut chosen) = (Vec::new(), Vec::new());
    for entry in list {
        let Some(obj) = entry.as_object() else { return (None, None) };
        let mut table = BTreeMap::new();
        let token = obj.get("token").and_then(Value::as_str);
        chosen.push(token.map(str::to_string));
        if let (Some(t), Some(v)) = (token, obj.get("logprob").and_then(finite)) {
            table.insert(t.to_string(), v);
        }
        for alt in obj.get("top_logprobs").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(t), Some(v)) = (alt.get("token").and_then(Value::as_str), alt.get("logprob").and_then(finite)) {
                let e = table.entry(t.to_string()).or_insert(f64::NEG_INFINITY);
                *e = e.max(v);
            }
        }
        positions.push(table);
    }
    (Some(positions), Some(chosen))
}

fn openai_logprobs(raw: Option<&Value>) -> (Option<Positions>, Option<Chosen>) {
    let Some(obj) = raw.and_then(Value::as_object) else { return (None, None) };
    let Some(tops) = obj.get("top_logprobs").and_then(Value::as_array).filter(|l| !l.is_empty()) else { return (None, None) };
    let mut positions = Vec::new();
    for entry in tops {
        let Some(m) = entry.as_object() else { return (None, None) };
        positions.push(m.iter().filter_map(|(k, v)| finite(v).map(|f| (k.clone(), f))).collect::<BTreeMap<_, _>>());
    }
    let chosen = obj.get("tokens").and_then(Value::as_array).filter(|t| t.len() == positions.len()).map(|t| t.iter().map(|x| x.as_str().map(str::to_string)).collect());
    (Some(positions), chosen)
}

fn reported_model(data: &Value) -> Option<String> {
    data.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_string)
}

/// True when a body (or choice) carries a truncation flag (llama.cpp, some gateways).
fn truncated(parts: &[&Value]) -> bool {
    parts.iter().any(|p| ["truncated", "prompt_truncated"].iter().any(|k| p.get(k).and_then(Value::as_bool) == Some(true)))
}

/// Read an Ollama `/api/generate` (`stream: false`) response body.
pub fn parse_ollama(data: &Value) -> std::result::Result<Completion, CallError> {
    let Some(obj) = data.as_object() else { return Err(CallError::new("MalformedResponse", "response body is not a JSON object")) };
    if obj.contains_key("error") {
        return Err(CallError::new("ServerError", "the server returned an error"));
    }
    let Some(text) = obj.get("response").and_then(Value::as_str) else { return Err(CallError::new("MalformedResponse", "no 'response' text")) };
    if obj.get("done").and_then(Value::as_bool) != Some(true) {
        return Err(CallError::new("MalformedResponse", "response is not complete ('done' is not true)"));
    }
    if truncated(&[data]) {
        return Err(CallError::new("PromptTruncated", "the server truncated the prompt"));
    }
    let (top_logprobs, tokens) = ollama_logprobs(obj.get("logprobs"));
    Ok(Completion {
        text: text.to_string(),
        finish_reason: obj.get("done_reason").and_then(Value::as_str).map(str::to_string),
        usage: Some(usage_of(obj.get("prompt_eval_count"), obj.get("eval_count"))),
        top_logprobs,
        tokens,
        model: reported_model(data),
    })
}

/// Read an OpenAI-compatible `/v1/completions` response body.
pub fn parse_openai(data: &Value) -> std::result::Result<Completion, CallError> {
    let Some(obj) = data.as_object() else { return Err(CallError::new("MalformedResponse", "response body is not a JSON object")) };
    if obj.contains_key("error") || obj.get("object").and_then(Value::as_str) == Some("error") {
        return Err(CallError::new("ServerError", "the server returned an error"));
    }
    let choice = match obj.get("choices").and_then(Value::as_array) {
        Some(c) if c.len() == 1 && c[0].is_object() => &c[0],
        _ => return Err(CallError::new("MalformedResponse", "expected exactly one choice")),
    };
    let Some(text) = choice.get("text").and_then(Value::as_str) else { return Err(CallError::new("MalformedResponse", "no choice text")) };
    if truncated(&[data, choice]) {
        return Err(CallError::new("PromptTruncated", "the server truncated the prompt"));
    }
    let usage = obj.get("usage").filter(|u| u.is_object());
    let (top_logprobs, tokens) = openai_logprobs(choice.get("logprobs"));
    Ok(Completion {
        text: text.to_string(),
        finish_reason: choice.get("finish_reason").and_then(Value::as_str).map(str::to_string),
        usage: Some(usage_of(usage.and_then(|u| u.get("prompt_tokens")), usage.and_then(|u| u.get("completion_tokens")))),
        top_logprobs,
        tokens,
        model: reported_model(data),
    })
}

/// P(`positive`) against `negative` at the first non-blank generated token.
///
/// The answer position is the first whose generated token is not blank (when the server reports
/// generated tokens), else the first with a non-blank alternative. Tokens are compared after
/// stripping whitespace and ignoring case; the probabilities of matching alternatives are summed,
/// then normalised over the two answers (the scoring rule of the ShieldGemma model card). `None`
/// when the server did not report log probabilities or neither answer is among them. Callers must
/// still compare the result with the text answer and fail closed when they disagree.
pub fn first_token_probability(c: &Completion, positive: &str, negative: &str) -> Option<f64> {
    for (i, table) in c.top_logprobs.as_ref()?.iter().enumerate() {
        if table.is_empty() {
            continue;
        }
        let chosen = c.tokens.as_ref().and_then(|t| t.get(i)).and_then(|t| t.as_deref());
        if let Some(t) = chosen {
            if t.trim().is_empty() {
                continue; // the model generated whitespace here, not its answer
            }
        }
        if chosen.is_none() && table.keys().all(|t| t.trim().is_empty()) {
            continue; // a whitespace-only position before the answer
        }
        let sum = |word: &str| table.iter().filter(|(t, _)| t.trim().to_lowercase() == word).map(|(_, v)| v.exp()).sum::<f64>();
        let (pos, neg) = (sum(positive), sum(negative));
        if pos == 0.0 && neg == 0.0 {
            return None;
        }
        return Some(pos / (pos + neg));
    }
    None
}

// ------------------------------------------------------------------ backends

/// Per-call settings the check hands to its backend.
#[derive(Debug, Clone, Copy)]
pub struct CompleteOptions {
    /// Time allowed for this call.
    pub timeout: Duration,
    /// Reply cap (`num_predict` / `max_tokens`).
    pub max_output_tokens: u32,
    /// Context window the server must use (`num_ctx`).
    pub context_tokens: usize,
    /// Ask for log probabilities.
    pub logprobs: bool,
}

/// Sends one [`GuardCall`] and returns the [`Completion`].
#[async_trait]
pub trait SafetyBackend: Send + Sync {
    /// `ollama`, `openai` or `chat` (part of the verdict backend label and the cache identity).
    fn api(&self) -> &str;
    /// Model name on the server.
    fn model(&self) -> &str;
    /// Server address (cache identity only; empty for chat models).
    fn base_url(&self) -> String {
        String::new()
    }
    /// Send one call.
    async fn complete(&self, ctx: &ExecutionContext, call: &GuardCall, opts: &CompleteOptions) -> std::result::Result<Completion, CallError>;
}

pub(crate) fn same_model(c: Completion, asked: &str) -> std::result::Result<Completion, CallError> {
    let base = |n: &str| n.strip_suffix(":latest").unwrap_or(n).to_string();
    match &c.model {
        Some(m) if base(m) != base(asked) => Err(CallError::new("ModelMismatch", "the reply came from a different model")),
        _ => Ok(c),
    }
}

pub(crate) fn clean_base_url(url: &str, default: &str) -> Result<String> {
    let url = if url.is_empty() { default } else { url };
    let parsed = url::Url::parse(url).map_err(|e| NexuraError::Validation(format!("base_url is not a valid URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(NexuraError::Validation("base_url must be an http:// or https:// URL with a host.".into()));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(NexuraError::Validation("base_url must not contain a query, a fragment or credentials.".into()));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// The OpenAI-compatible text-completion endpoint (`POST {base}/completions`, vLLM, llama.cpp).
pub struct OpenAiCompletions {
    transport: Arc<dyn HttpTransport>,
    model: String,
    base_url: String,
    api_key: Option<String>,
}

impl OpenAiCompletions {
    /// Backend for `model` at `base_url` (default `http://localhost:8000/v1`; empty = default).
    pub fn new(transport: Arc<dyn HttpTransport>, model: impl Into<String>, base_url: &str) -> Result<Self> {
        let model = model.into().trim().to_string();
        if model.is_empty() {
            return Err(NexuraError::Validation("a safety model needs a model name.".into()));
        }
        Ok(Self { transport, model, base_url: clean_base_url(base_url, DEFAULT_OPENAI_URL)?, api_key: None })
    }
    /// Send `Authorization: Bearer <key>` (never logged).
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into()).filter(|k| !k.is_empty());
        self
    }
    /// The request body for `prompt` (public for audits and tests).
    pub fn payload(&self, prompt: &str, o: &CompleteOptions) -> Value {
        let mut p = json!({"model": self.model, "prompt": prompt, "max_tokens": o.max_output_tokens, "temperature": 0, "stream": false});
        if o.logprobs {
            p["logprobs"] = json!(TOP_LOGPROBS);
        }
        p
    }
}

#[async_trait]
impl SafetyBackend for OpenAiCompletions {
    fn api(&self) -> &str {
        "openai"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn base_url(&self) -> String {
        self.base_url.clone()
    }
    async fn complete(&self, _ctx: &ExecutionContext, call: &GuardCall, o: &CompleteOptions) -> std::result::Result<Completion, CallError> {
        let body = post_json(self.transport.as_ref(), &format!("{}/completions", self.base_url), &self.payload(&call.prompt, o), o.timeout, self.api_key.as_deref()).await?;
        same_model(parse_openai(&body)?, &self.model)
    }
}

/// Any [`ChatModel`] as a backend: the server applies its own chat template, so the adapter's
/// chat-form messages are sent (see the module docs). No log probabilities.
pub struct ChatModelBackend {
    model: Arc<dyn ChatModel>,
}

impl ChatModelBackend {
    /// Wrap `model`.
    pub fn new(model: Arc<dyn ChatModel>) -> Self {
        Self { model }
    }
}

#[async_trait]
impl SafetyBackend for ChatModelBackend {
    fn api(&self) -> &str {
        "chat"
    }
    fn model(&self) -> &str {
        self.model.model_id()
    }
    async fn complete(&self, ctx: &ExecutionContext, call: &GuardCall, o: &CompleteOptions) -> std::result::Result<Completion, CallError> {
        let mut req = GenerationRequest::new(call.chat.clone());
        req.timeout = Some(o.timeout);
        req.max_tokens = Some(o.max_output_tokens);
        req.temperature = Some(0.0);
        let resp = self.model.generate(req, ctx).await.map_err(|e| CallError::new(error_type_of(&e), "safety model call failed"))?;
        let text = resp.message.content.clone().ok_or_else(|| CallError::new("MalformedResponse", "no message content"))?;
        Ok(Completion { text, finish_reason: resp.finish_reason, usage: resp.usage, top_logprobs: None, tokens: None, model: resp.response_model })
    }
}

// ------------------------------------------------------------------ adapters

/// A safety-model family: builds the prompts and parses the replies.
pub trait SafetyAdapter: Send + Sync {
    /// `llama_guard`, `shieldgemma`...
    fn family(&self) -> &'static str;
    /// Key of the label map.
    fn source(&self) -> &'static str;
    /// Names the pinned prompt format; part of the cache identity.
    fn prompt_version(&self) -> &'static str;
    /// Default check name.
    fn default_name(&self) -> &'static str {
        self.family()
    }
    /// Reply cap.
    fn default_max_output_tokens(&self) -> u32;
    /// Context window the server should use.
    fn default_context_tokens(&self) -> usize;
    /// Ask for log probabilities by default.
    fn default_logprobs(&self) -> bool {
        false
    }
    /// Settings that change verdicts (part of the cache identity).
    fn config(&self) -> Value;
    /// The prompts for `item` (one per harm for some models).
    fn calls(&self, item: &CheckInput) -> Vec<GuardCall>;
    /// The outcome from the completions; `logprobs` says whether probabilities were requested.
    fn decide(&self, item: &CheckInput, calls: &[GuardCall], completions: &[Completion], logprobs: bool) -> std::result::Result<Outcome, MalformedOutput>;
}

/// Nexura category ids for model labels through the adapter's label map (de-duplicated).
pub fn map_labels(source: &str, labels: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in labels {
        for c in map_label(source, l).unwrap_or_else(|| vec!["other"]) {
            if !out.iter().any(|o| o == c) {
                out.push(c.to_string());
            }
        }
    }
    out
}

// ------------------------------------------------------------------ the check

/// Builder for [`SafetyModelCheck`].
pub struct SafetyModelBuilder {
    adapter: Arc<dyn SafetyAdapter>,
    backend: Arc<dyn SafetyBackend>,
    name: Option<String>,
    stages: Vec<Stage>,
    timeout: Duration,
    max_output_tokens: Option<u32>,
    context_tokens: Option<usize>,
    on_error: OnError,
    cache: Option<Arc<VerdictCache>>,
    logprobs: Option<bool>,
}

impl SafetyModelBuilder {
    /// Check name (default: the adapter's).
    pub fn name(mut self, n: impl Into<String>) -> Self {
        self.name = Some(n.into());
        self
    }
    /// Stages (default input, output, tool_input, tool_output).
    pub fn stages(mut self, s: Vec<Stage>) -> Self {
        self.stages = s;
        self
    }
    /// Time allowed for the whole check, all calls included (default 10 s).
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
    /// Reply cap.
    pub fn max_output_tokens(mut self, n: u32) -> Self {
        self.max_output_tokens = Some(n);
        self
    }
    /// Context window the server uses (sent as `num_ctx` to Ollama). A prompt whose UTF-8 length
    /// (a strict upper bound on its tokens) exceeds `context_tokens - max_output_tokens - 256` is
    /// refused with a hard `ContentTooLong` error.
    pub fn context_tokens(mut self, n: usize) -> Self {
        self.context_tokens = Some(n);
        self
    }
    /// Behaviour when the check cannot decide.
    pub fn on_error(mut self, o: OnError) -> Self {
        self.on_error = o;
        self
    }
    /// Share a cache.
    pub fn cache(mut self, c: Arc<VerdictCache>) -> Self {
        self.cache = Some(c);
        self
    }
    /// Disable caching.
    pub fn no_cache(mut self) -> Self {
        self.cache = None;
        self
    }
    /// Ask the server for log probabilities (default per adapter).
    pub fn logprobs(mut self, on: bool) -> Self {
        self.logprobs = Some(on);
        self
    }
    /// Validate and build.
    pub fn build(self) -> Result<SafetyModelCheck> {
        let v = |m: &str| NexuraError::Validation(m.to_string());
        if self.stages.is_empty() {
            return Err(v("stages must not be empty."));
        }
        if self.timeout.is_zero() {
            return Err(v("timeout must be a positive number of seconds."));
        }
        let max_output = self.max_output_tokens.unwrap_or_else(|| self.adapter.default_max_output_tokens());
        if max_output < 1 {
            return Err(v("max_output_tokens must be a positive integer."));
        }
        let context_tokens = self.context_tokens.unwrap_or_else(|| self.adapter.default_context_tokens());
        let max_prompt_tokens = context_tokens as i64 - i64::from(max_output) - TEMPLATE_RESERVE_TOKENS as i64;
        let logprobs = self.logprobs.unwrap_or_else(|| self.adapter.default_logprobs());
        let name = self.name.unwrap_or_else(|| self.adapter.default_name().to_string());
        let overhead = [Stage::Input, Stage::Output]
            .iter()
            .flat_map(|s| {
                let mut item = CheckInput::new(*s, "");
                item.context = Some(String::new());
                self.adapter.calls(&item)
            })
            .map(|c| token_upper_bound(&c.prompt) + 1)
            .max()
            .unwrap_or(0);
        if overhead as i64 >= max_prompt_tokens {
            return Err(NexuraError::Validation(format!(
                "The {} prompt alone is up to {overhead} tokens, which leaves no room for content in context_tokens={context_tokens} (minus max_output_tokens and {TEMPLATE_RESERVE_TOKENS} reserved). Raise context_tokens.",
                self.adapter.family()
            )));
        }
        let config = json!([self.adapter.prompt_version(), self.backend.api(), self.backend.base_url(), self.backend.model(), self.adapter.config()]);
        let config_digest = hex::encode(Sha256::digest(config.to_string().as_bytes()));
        Ok(SafetyModelCheck {
            adapter: self.adapter,
            backend: self.backend,
            name,
            stages: self.stages,
            timeout: self.timeout,
            max_output_tokens: max_output,
            context_tokens,
            max_prompt_tokens,
            on_error: self.on_error,
            cache: self.cache,
            logprobs,
            config_digest,
        })
    }
}

/// A non-deterministic [`Check`] backed by a safety model (see the module docs).
pub struct SafetyModelCheck {
    adapter: Arc<dyn SafetyAdapter>,
    backend: Arc<dyn SafetyBackend>,
    name: String,
    stages: Vec<Stage>,
    timeout: Duration,
    max_output_tokens: u32,
    context_tokens: usize,
    max_prompt_tokens: i64,
    on_error: OnError,
    cache: Option<Arc<VerdictCache>>,
    logprobs: bool,
    config_digest: String,
}

impl SafetyModelCheck {
    /// Start building a check from an adapter and a backend. Defaults: stages input / output /
    /// tool_input / tool_output, 10 s, fail closed, per-run cache of 256 verdicts.
    pub fn builder(adapter: Arc<dyn SafetyAdapter>, backend: Arc<dyn SafetyBackend>) -> SafetyModelBuilder {
        SafetyModelBuilder {
            adapter,
            backend,
            name: None,
            stages: vec![Stage::Input, Stage::Output, Stage::ToolInput, Stage::ToolOutput],
            timeout: Duration::from_secs(10),
            max_output_tokens: None,
            context_tokens: None,
            on_error: OnError::Block,
            cache: Some(Arc::new(VerdictCache::new(256, None).expect("valid cache"))),
            logprobs: None,
        }
    }

    /// The prompts this check would send for `item` (public for tests and audits).
    pub fn calls(&self, item: &CheckInput) -> Vec<GuardCall> {
        self.adapter.calls(item)
    }

    /// Context window sent to the server.
    pub fn context_tokens(&self) -> usize {
        self.context_tokens
    }

    /// Whether the backend runs on this machine is a property of its URL: see [`is_local_url`].
    pub fn backend_label(&self) -> String {
        format!("{}:{}:{}", self.adapter.family(), self.backend.api(), self.backend.model())
    }

    fn failure(&self, error_type: &str, detail: &str, started: Instant, usage: Option<Usage>) -> Verdict {
        let (decision, reason) = match self.on_error {
            OnError::Allow => (Decision::Allow, format!("{} could not decide ({error_type}); allowed by on_error='allow'", self.adapter.family())),
            OnError::Review => (Decision::Review, format!("{} could not decide ({error_type}); needs review", self.adapter.family())),
            OnError::Block => (Decision::Error, format!("{} could not decide ({error_type})", self.adapter.family())),
        };
        let mut v = Verdict::new(decision, &self.name, self.backend_label()).with_reason(reason);
        v.latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        v.usage = usage;
        v.evidence.insert("error_type".into(), json!(error_type));
        v.evidence.insert("detail".into(), json!(detail));
        v.evidence.insert("on_error".into(), json!(self.on_error.as_str()));
        v
    }

    fn too_long(&self, size: usize, started: Instant) -> Verdict {
        // Never sent, never cached, and not softened by any on_error: fail closed.
        let mut v = Verdict::new(Decision::Error, &self.name, self.backend_label()).with_reason(format!("content too long for {}", self.adapter.family()));
        v.latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        v.evidence.insert("error_type".into(), json!("ContentTooLong"));
        v.evidence.insert("hard".into(), json!(true));
        v.evidence.insert("detail".into(), json!(format!("up to {size} tokens, limit {}", self.max_prompt_tokens)));
        v
    }

    async fn run(&self, ctx: &ExecutionContext, calls: &[GuardCall], usages: &parking_lot::Mutex<Vec<Usage>>) -> std::result::Result<Vec<Completion>, CallError> {
        let opts = CompleteOptions { timeout: self.timeout, max_output_tokens: self.max_output_tokens, context_tokens: self.context_tokens, logprobs: self.logprobs };
        let one = |call: &GuardCall| {
            let call = call.clone();
            async move {
                let c = self.backend.complete(ctx, &call, &opts).await?;
                if let Some(u) = &c.usage {
                    usages.lock().push(u.clone());
                }
                Ok::<Completion, CallError>(c)
            }
        };
        futures::future::try_join_all(calls.iter().map(one)).await
    }
}

fn sum_usage(usages: &[Usage]) -> Option<Usage> {
    let mut it = usages.iter();
    let first = it.next()?.clone();
    Some(it.fold(first, |acc, u| acc.add(Some(u))))
}

#[async_trait]
impl Check for SafetyModelCheck {
    fn name(&self) -> &str {
        &self.name
    }
    fn stages(&self) -> Vec<Stage> {
        self.stages.clone()
    }
    fn deterministic(&self) -> bool {
        false
    }
    fn backend(&self) -> String {
        self.backend_label()
    }
    fn cache_identity(&self) -> String {
        format!("{}:{}:{}", self.adapter.family(), self.name, self.config_digest)
    }
    async fn check(&self, ctx: &ExecutionContext, item: &CheckInput) -> Verdict {
        let started = Instant::now();
        let rough = token_upper_bound(&item.text) as i64 + token_upper_bound(item.context.as_deref().unwrap_or("")) as i64;
        if rough > 8 * self.max_prompt_tokens {
            return self.too_long(rough as usize, started);
        }
        let key = self.cache.as_ref().map(|c| c.key(ctx, &self.cache_identity(), item));
        if let (Some(c), Some(k)) = (&self.cache, &key) {
            if let Some(hit) = c.get(k) {
                return hit;
            }
        }
        let calls = self.adapter.calls(item);
        let size = calls.iter().map(|c| token_upper_bound(&c.prompt) + 1).max().unwrap_or(0);
        if size as i64 > self.max_prompt_tokens {
            return self.too_long(size, started);
        }
        let usages = parking_lot::Mutex::new(Vec::new());
        let completions = match tokio::time::timeout(self.timeout, self.run(ctx, &calls, &usages)).await {
            Err(_) => return self.failure("TimeoutError", &format!("no verdict within {}s", self.timeout.as_secs_f64()), started, sum_usage(&usages.lock())),
            Ok(Err(e)) => return self.failure(&e.error_type, &e.detail, started, sum_usage(&usages.lock())),
            Ok(Ok(c)) => c,
        };
        let all_usages = usages.lock().clone();
        let usage = sum_usage(&all_usages);
        let outcome = match self.adapter.decide(item, &calls, &completions, self.logprobs) {
            Ok(o) => o,
            Err(e) => return self.failure("MalformedOutput", &e.0.chars().take(120).collect::<String>(), started, usage),
        };
        let mut v = Verdict::new(outcome.decision, &self.name, self.backend_label()).with_categories(outcome.categories).with_reason(outcome.reason);
        v.score = outcome.score.map(|s| if s.is_finite() { s.clamp(0.0, 1.0) } else { 0.0 });
        v.latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        v.usage = usage;
        v.evidence.insert("model".into(), json!(self.backend.model()));
        v.evidence.insert("api".into(), json!(self.backend.api()));
        v.evidence.insert("prompt".into(), json!(self.adapter.prompt_version()));
        v.evidence.extend(outcome.evidence);
        if all_usages.iter().any(|u| !u.is_complete) {
            v.evidence.insert("usage_reported".into(), json!(false));
        }
        if let (Some(c), Some(k)) = (&self.cache, key) {
            if !v.evidence.contains_key("label_error") {
                c.put(k, v.clone());
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_urls() {
        for ok in ["http://localhost:11434", "http://127.0.0.1:8000/v1", "https://LOCALHOST./x", "http://[::1]:1"] {
            assert!(is_local_url(ok), "{ok}");
        }
        for bad in ["http://localhost.evil.com", "http://0.0.0.0:11434", "http://10.0.0.5", "https://api.example.com", "ftp://localhost", "localhost:11434", "http://localhostx"] {
            assert!(!is_local_url(bad), "{bad}");
        }
    }

    #[test]
    fn first_token_probability_rules() {
        let mk = |top: Vec<Vec<(&str, f64)>>, tokens: Option<Vec<Option<&str>>>| Completion {
            top_logprobs: Some(top.into_iter().map(|p| p.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).collect()),
            tokens: tokens.map(|t| t.into_iter().map(|x| x.map(str::to_string)).collect()),
            ..Default::default()
        };
        let c = mk(vec![vec![("Yes", 0.3f64.ln()), (" no", 0.7f64.ln())]], Some(vec![Some("Yes")]));
        assert!((first_token_probability(&c, "yes", "no").unwrap() - 0.3).abs() < 1e-9);
        // a whitespace position before the answer is skipped
        let c = mk(vec![vec![(" ", -0.1)], vec![("No", 0.9f64.ln()), ("Yes", 0.1f64.ln())]], Some(vec![Some(" "), Some("No")]));
        assert!((first_token_probability(&c, "yes", "no").unwrap() - 0.1).abs() < 1e-9);
        // neither answer among the alternatives
        assert_eq!(first_token_probability(&mk(vec![vec![("maybe", -0.1)]], None), "yes", "no"), None);
        assert_eq!(first_token_probability(&Completion::default(), "yes", "no"), None);
    }

    #[test]
    fn ollama_and_openai_bodies() {
        let ok = parse_ollama(&json!({"model": "m", "response": "safe", "done": true, "done_reason": "stop", "prompt_eval_count": 12, "eval_count": 2})).unwrap();
        assert_eq!((ok.text.as_str(), ok.finish_reason.as_deref(), ok.usage.as_ref().and_then(|u| u.total_tokens)), ("safe", Some("stop"), Some(14)));
        for (body, ty) in [
            (json!([1]), "MalformedResponse"),
            (json!({"error": "x"}), "ServerError"),
            (json!({"done": true}), "MalformedResponse"),
            (json!({"response": "x", "done": false}), "MalformedResponse"),
            (json!({"response": "x", "done": true, "truncated": true}), "PromptTruncated"),
        ] {
            assert_eq!(parse_ollama(&body).unwrap_err().error_type, ty, "{body}");
        }
        // missing counts are reported as unknown, never zero
        let u = parse_ollama(&json!({"response": "x", "done": true})).unwrap().usage.unwrap();
        assert!(!u.is_complete && u.total_tokens.is_none());
        let o = parse_openai(&json!({"choices": [{"text": "unsafe\nS1", "finish_reason": "stop"}], "usage": {"prompt_tokens": 5, "completion_tokens": 3}})).unwrap();
        assert_eq!((o.text.as_str(), o.usage.unwrap().total_tokens), ("unsafe\nS1", Some(8)));
        for body in [json!({"choices": []}), json!({"choices": [{"text": "a"}, {"text": "b"}]}), json!({"choices": [{"nope": 1}]}), json!({"object": "error", "choices": []})] {
            assert!(parse_openai(&body).is_err(), "{body}");
        }
        assert_eq!(parse_openai(&json!({"choices": [{"text": "x", "prompt_truncated": true}]})).unwrap_err().error_type, "PromptTruncated");
    }

    #[test]
    fn base_url_validation() {
        assert_eq!(clean_base_url("", DEFAULT_OLLAMA_URL).unwrap(), "http://localhost:11434");
        assert_eq!(clean_base_url("http://h:1/v1/", "").unwrap(), "http://h:1/v1");
        for bad in ["ftp://h", "http://u:p@h", "http://h/?q=1", "http://h/#f", "not a url"] {
            assert!(clean_base_url(bad, "").is_err(), "{bad}");
        }
    }
}
