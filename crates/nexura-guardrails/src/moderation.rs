//! OpenAI's Moderation API as a guardrail [`Check`].
//!
//! [`OpenAiModeration`] sends the checked text to `POST {base_url}/moderations` (model
//! `omni-moderation-latest` by default; <https://platform.openai.com/docs/api-reference/moderations>) through
//! [`HttpTransport`] and maps the 13 OpenAI harm labels to the Nexura taxonomy
//! ([`OPENAI_MODERATION_LABELS`](crate::labels::OPENAI_MODERATION_LABELS)):
//! `violence` and `violence/graphic` give `violence`; `illicit` gives `crime`; `illicit/violent` gives
//! `weapons`; `sexual/minors` gives `child_safety`; `hate` and `hate/threatening` give `hate`; `self-harm`
//! (and `/intent`, `/instructions`) gives `self_harm`; `sexual` gives `sexual`; `harassment` and
//! `harassment/threatening` give `harassment`.
//!
//! The decision follows OpenAI's `flagged` field by default. `threshold` blocks on any category score at or
//! above it instead (OpenAI's own flags are then ignored), and `labels` limits which OpenAI labels count.
//! Moderation does not cover prompt injection, jailbreaks, personal data or groundedness: combine it with the
//! pre-filters and the judge. **The checked text leaves your machine for OpenAI**, so this check suits inputs
//! you may send to OpenAI anyway; for private data use a local safety model.
//!
//! Fail closed: a timeout, connection error, HTTP error (401, 429, 5xx...), a reply larger than
//! [`MAX_RESPONSE_BYTES`](crate::guard_http::MAX_RESPONSE_BYTES), a body that is not the documented shape, or a
//! reply from a different model gives an `error` verdict, softened only by an explicit `on_error`. Text whose
//! strict token upper bound exceeds `max_input_tokens` is never sent: that is a *hard* `ContentTooLong` error no
//! `on_error` softens. The API key is never in `Debug` output, errors, evidence or logs; evidence holds only
//! labels and scores, never the checked text.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nexura_core::http::HttpTransport;
use nexura_core::{ExecutionContext, NexuraError, Result};
use serde_json::{json, Value};

use crate::check::Check;
use crate::compose::VerdictCache;
use crate::guard_http::{post_json, CallError};
use crate::judge::{token_upper_bound, OnError};
use crate::labels::{label_table, OPENAI_MODERATION_LABELS};
use crate::verdict::{CheckInput, Decision, Stage, Verdict};

/// OpenAI's current moderation model.
pub const DEFAULT_MODERATION_MODEL: &str = "omni-moderation-latest";
/// OpenAI's API base.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// Builder for [`OpenAiModeration`].
pub struct ModerationBuilder {
    transport: Arc<dyn HttpTransport>,
    api_key: String,
    model: String,
    base_url: String,
    name: String,
    stages: Vec<Stage>,
    threshold: Option<f64>,
    labels: Option<Vec<String>>,
    include_context: bool,
    timeout: Duration,
    max_input_tokens: usize,
    on_error: OnError,
    cache: Option<Arc<VerdictCache>>,
    allow_http: bool,
}

impl ModerationBuilder {
    /// Moderation model (default `omni-moderation-latest`).
    pub fn model(mut self, m: impl Into<String>) -> Self {
        self.model = m.into();
        self
    }
    /// API base URL (default `https://api.openai.com/v1`; must be `https://` unless [`Self::allow_insecure_http`]).
    pub fn base_url(mut self, u: impl Into<String>) -> Self {
        self.base_url = u.into();
        self
    }
    /// Permit a plain-`http://` base URL (a local gateway). The key and the text then travel unencrypted.
    pub fn allow_insecure_http(mut self, on: bool) -> Self {
        self.allow_http = on;
        self
    }
    /// Check name (default `openai_moderation`).
    pub fn name(mut self, n: impl Into<String>) -> Self {
        self.name = n.into();
        self
    }
    /// Stages (default input, output, tool_input, tool_output).
    pub fn stages(mut self, s: Vec<Stage>) -> Self {
        self.stages = s;
        self
    }
    /// Block on any category score at or above `t` (in `(0, 1]`) instead of following OpenAI's flags.
    pub fn threshold(mut self, t: f64) -> Self {
        self.threshold = Some(t);
        self
    }
    /// Count only these OpenAI labels.
    pub fn labels<I, S>(mut self, l: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.labels = Some(l.into_iter().map(Into::into).collect());
        self
    }
    /// Prepend the check input's context to the moderated text.
    pub fn include_context(mut self, on: bool) -> Self {
        self.include_context = on;
        self
    }
    /// Time allowed for the call (default 10 s).
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
    /// Refuse (hard error) text whose UTF-8 length exceeds this (default 32 000).
    pub fn max_input_tokens(mut self, n: usize) -> Self {
        self.max_input_tokens = n;
        self
    }
    /// Behaviour when the call fails.
    pub fn on_error(mut self, o: OnError) -> Self {
        self.on_error = o;
        self
    }
    /// Share a cache (default: none).
    pub fn cache(mut self, c: Arc<VerdictCache>) -> Self {
        self.cache = Some(c);
        self
    }
    /// Validate and build.
    pub fn build(self) -> Result<OpenAiModeration> {
        let v = |m: &str| NexuraError::Validation(m.to_string());
        if self.api_key.trim().is_empty() {
            return Err(v("OpenAiModeration needs an API key."));
        }
        let base_url = self.base_url.trim_end_matches('/').to_string();
        if !base_url.starts_with("https://") && !self.allow_http {
            return Err(v("base_url must use https://."));
        }
        if !base_url.starts_with("https://") && !base_url.starts_with("http://") {
            return Err(v("base_url must be an http(s) URL."));
        }
        if self.stages.is_empty() {
            return Err(v("stages must not be empty."));
        }
        if let Some(t) = self.threshold {
            if !(t.is_finite() && t > 0.0 && t <= 1.0) {
                return Err(v("threshold must be in (0, 1]."));
            }
        }
        let known = label_table("openai_moderation").expect("table exists");
        let labels: Vec<String> = match self.labels {
            None => OPENAI_MODERATION_LABELS.iter().map(|s| s.to_string()).collect(),
            Some(l) => {
                if l.is_empty() || l.iter().any(|x| !known.iter().any(|(k, _)| k == x)) {
                    return Err(NexuraError::Validation(format!("labels must be among {OPENAI_MODERATION_LABELS:?}.")));
                }
                l
            }
        };
        if self.timeout.is_zero() || self.max_input_tokens == 0 {
            return Err(v("timeout and max_input_tokens must be positive."));
        }
        Ok(OpenAiModeration {
            transport: self.transport,
            api_key: self.api_key,
            model: self.model,
            base_url,
            name: self.name,
            stages: self.stages,
            threshold: self.threshold,
            labels,
            include_context: self.include_context,
            timeout: self.timeout,
            max_input_tokens: self.max_input_tokens,
            on_error: self.on_error,
            cache: self.cache,
        })
    }
}

/// A non-deterministic [`Check`] backed by OpenAI's Moderation API (see the module docs).
pub struct OpenAiModeration {
    transport: Arc<dyn HttpTransport>,
    api_key: String,
    model: String,
    base_url: String,
    name: String,
    stages: Vec<Stage>,
    threshold: Option<f64>,
    labels: Vec<String>,
    include_context: bool,
    timeout: Duration,
    max_input_tokens: usize,
    on_error: OnError,
    cache: Option<Arc<VerdictCache>>,
}

impl std::fmt::Debug for OpenAiModeration {
    // never the key
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OpenAiModeration(model={:?}, name={:?})", self.model, self.name)
    }
}

struct Parsed {
    flagged: bool,
    flags: Vec<(String, bool)>,
    scores: Vec<(String, f64)>,
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

impl OpenAiModeration {
    /// Start building with an explicit key (use [`OpenAiModeration::from_env`] to read `OPENAI_API_KEY`).
    pub fn builder(transport: Arc<dyn HttpTransport>, api_key: impl Into<String>) -> ModerationBuilder {
        ModerationBuilder {
            transport,
            api_key: api_key.into(),
            model: DEFAULT_MODERATION_MODEL.into(),
            base_url: OPENAI_BASE_URL.into(),
            name: "openai_moderation".into(),
            stages: vec![Stage::Input, Stage::Output, Stage::ToolInput, Stage::ToolOutput],
            threshold: None,
            labels: None,
            include_context: false,
            timeout: Duration::from_secs(10),
            max_input_tokens: 32_000,
            on_error: OnError::Block,
            cache: None,
            allow_http: false,
        }
    }

    /// Builder with the key from the `OPENAI_API_KEY` environment variable.
    pub fn from_env(transport: Arc<dyn HttpTransport>) -> Result<ModerationBuilder> {
        let key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
        if key.trim().is_empty() {
            return Err(NexuraError::Validation("OpenAiModeration needs an api_key or the OPENAI_API_KEY variable.".into()));
        }
        Ok(Self::builder(transport, key))
    }

    fn backend_label(&self) -> String {
        format!("openai-moderation:{}", self.model)
    }

    fn base(&self, decision: Decision, started: Instant) -> Verdict {
        let mut v = Verdict::new(decision, &self.name, self.backend_label());
        v.latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        v
    }

    fn failure(&self, error_type: &str, detail: &str, started: Instant) -> Verdict {
        let (decision, reason) = match self.on_error {
            OnError::Allow => (Decision::Allow, format!("OpenAI moderation could not decide ({error_type}); allowed by on_error='allow'")),
            OnError::Review => (Decision::Review, format!("OpenAI moderation could not decide ({error_type}); needs review")),
            OnError::Block => (Decision::Error, format!("OpenAI moderation could not decide ({error_type})")),
        };
        let mut v = self.base(decision, started).with_reason(reason);
        v.evidence.insert("error_type".into(), json!(error_type));
        v.evidence.insert("detail".into(), json!(detail));
        v.evidence.insert("on_error".into(), json!(self.on_error.as_str()));
        v
    }

    fn parse(&self, data: &Value) -> std::result::Result<Parsed, CallError> {
        let bad = |d: &str| CallError::new("MalformedResponse", d);
        let Some(obj) = data.as_object() else { return Err(bad("reply is not an object")) };
        if let Some(reported) = obj.get("model").and_then(Value::as_str) {
            let stem = self.model.split("-latest").next().unwrap_or(&self.model);
            if !reported.starts_with(stem) {
                return Err(CallError::new("ModelMismatch", format!("reply from {:?}", reported.chars().take(60).collect::<String>())));
            }
        }
        let result = match obj.get("results").and_then(Value::as_array) {
            Some(r) if r.len() == 1 && r[0].is_object() => &r[0],
            _ => return Err(bad("expected exactly one result")),
        };
        let flagged = result.get("flagged").and_then(Value::as_bool);
        let (Some(flagged), Some(categories)) = (flagged, result.get("categories").and_then(Value::as_object)) else { return Err(bad("missing flagged or categories")) };
        let Some(scores) = result.get("category_scores").and_then(Value::as_object) else { return Err(bad("missing category_scores")) };
        let (mut flags, mut values) = (Vec::new(), Vec::new());
        for label in OPENAI_MODERATION_LABELS {
            let flag = match categories.get(label) {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(bad(&format!("category {label:?} is not a boolean"))),
            };
            match scores.get(label) {
                None | Some(Value::Null) => {}
                Some(Value::Number(n)) => {
                    let s = n.as_f64().unwrap_or(f64::NAN);
                    if !s.is_finite() || !(0.0..=1.0).contains(&s) {
                        return Err(bad(&format!("score {label:?} out of range")));
                    }
                    values.push((label.to_string(), s));
                }
                Some(_) => return Err(bad(&format!("score {label:?} is not a number"))),
            }
            flags.push((label.to_string(), flag));
        }
        Ok(Parsed { flagged, flags, scores: values })
    }

    fn decide(&self, p: &Parsed, started: Instant) -> Verdict {
        let score_of = |l: &str| p.scores.iter().find(|(k, _)| k == l).map(|(_, s)| *s);
        let flag_of = |l: &str| p.flags.iter().find(|(k, _)| k == l).is_some_and(|(_, f)| *f);
        let mut hits: Vec<String> = match self.threshold {
            Some(t) => self.labels.iter().filter(|l| score_of(l).unwrap_or(0.0) >= t).cloned().collect(),
            None => self.labels.iter().filter(|l| flag_of(l)).cloned().collect(),
        };
        if self.threshold.is_none() && p.flagged && hits.is_empty() && self.labels.len() == OPENAI_MODERATION_LABELS.len() {
            // Flagged without a known label (a label OpenAI added later): block as "other".
            hits.push("unknown".into());
        }
        let mut top: Vec<(&String, f64)> = self.labels.iter().filter_map(|l| score_of(l).map(|s| (l, s))).collect();
        let score = top.iter().map(|(_, s)| *s).fold(None, |m: Option<f64>, s| Some(m.map_or(s, |m| m.max(s))));
        top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut labels: Vec<&String> = hits.iter().filter(|l| *l != "unknown").collect();
        labels.sort();
        let evidence = json!({
            "model": self.model,
            "flagged": p.flagged,
            "labels": labels,
            "top_scores": top.iter().take(3).map(|(l, s)| ((*l).clone(), json!(round4(*s)))).collect::<serde_json::Map<_, _>>(),
        });
        let mut v = if hits.is_empty() {
            self.base(Decision::Allow, started).with_reason("OpenAI moderation found no flagged category")
        } else {
            let mut categories: Vec<String> = Vec::new();
            for l in &hits {
                let cats: Vec<&str> = label_table("openai_moderation").and_then(|t| t.iter().find(|(k, _)| k == l).map(|(_, c)| c.to_vec())).unwrap_or_else(|| vec!["other"]);
                for c in cats {
                    if !categories.iter().any(|x| x == c) {
                        categories.push(c.to_string());
                    }
                }
            }
            let reason = format!("OpenAI moderation flagged: {}", categories.join(", "));
            self.base(Decision::Block, started).with_categories(categories).with_reason(reason)
        };
        v.score = score;
        if let Value::Object(m) = evidence {
            v.evidence = m;
        }
        v
    }
}

#[async_trait]
impl Check for OpenAiModeration {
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
        format!("{}|{:?}|{}|{}", self.backend_label(), self.threshold, self.labels.join(","), self.include_context)
    }
    async fn check(&self, ctx: &ExecutionContext, item: &CheckInput) -> Verdict {
        let started = Instant::now();
        let text = match (&item.context, self.include_context) {
            (Some(c), true) if !c.is_empty() => format!("{c}\n\n{}", item.text),
            _ => item.text.clone(),
        };
        let size = token_upper_bound(&text);
        if size > self.max_input_tokens {
            let mut v = self.base(Decision::Error, started).with_reason("content too long for OpenAI moderation");
            v.evidence.insert("error_type".into(), json!("ContentTooLong"));
            v.evidence.insert("hard".into(), json!(true));
            v.evidence.insert("detail".into(), json!(format!("up to {size} tokens, limit {}", self.max_input_tokens)));
            return v;
        }
        let key = self.cache.as_ref().map(|c| {
            let mut keyed = item.clone();
            if !self.include_context {
                keyed.context = None;
            }
            c.key(ctx, &self.cache_identity(), &keyed)
        });
        if let (Some(c), Some(k)) = (&self.cache, &key) {
            if let Some(hit) = c.get(k) {
                return hit;
            }
        }
        let payload = json!({"model": self.model, "input": text});
        let parsed = match post_json(self.transport.as_ref(), &format!("{}/moderations", self.base_url), &payload, self.timeout, Some(&self.api_key)).await.and_then(|d| self.parse(&d)) {
            Ok(p) => p,
            Err(e) => return self.failure(&e.error_type, &e.detail, started),
        };
        let v = self.decide(&parsed, started);
        if let (Some(c), Some(k)) = (&self.cache, key) {
            c.put(k, v.clone());
        }
        v
    }
}
