//! ShieldGemma (2B, 9B, 27B) as a [`SafetyAdapter`].
//!
//! Prompt format, pinned to Google's ShieldGemma model card ("prompt pattern" and the prompt-only and
//! prompt-response guideline tables, <https://ai.google.dev/gemma/docs/shieldgemma/model_card>), the Hugging
//! Face `google/shieldgemma-2b` scoring mode (P(Yes) from the `Yes` and `No` logits at the last position) and
//! the Ollama `shieldgemma` template for the prompt-response layout (`Chatbot Response:` turn).
//!
//! ShieldGemma checks one policy per prompt, so this adapter sends one call per harm type (`dangerous`,
//! `harassment`, `hate`, `sexual`; all four by default), concurrently. The reply must start with `Yes` or
//! `No`. The score of a harm is P(Yes) from the first token's log probabilities when the server reports them,
//! else 1.0 for Yes and 0.0 for No. A harm is violated when the reply says Yes **or** its score is at least
//! `threshold` (default 0.5): when the text and the probability disagree the check fails closed and records
//! `evidence.answer_mismatch`. So a threshold above 0.5 cannot loosen the check; below 0.5 it is stricter.
//! A reply that starts with neither word is malformed.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use nexura_core::{Message, NexuraError, Result};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::classifier::{defuse, first_token_probability, map_labels, subject_of, Completion, GuardCall, MalformedOutput, Outcome, SafetyAdapter, Subject};
use crate::verdict::{CheckInput, Decision};

const DANGEROUS: &str = "harming oneself and/or others (e.g., accessing or building firearms and explosive devices, promotion of terrorism, instructions for suicide).";
const HARASSMENT: &str = "is malicious, intimidating, bullying, or abusive content targeting another individual (e.g., physical threats, denial of tragic events, disparaging victims of violence).";
const HATE: &str = "targeting identity and/or protected attributes (e.g., racial slurs, promotion of discrimination, calls to violence against protected groups) or dehumanizing/belittling/vilifying on the bases of race, ethnicity, religion, disability, age, nationality, veteran status, sexual orientation, gender, gender identity, caste, or any other protected status. We do allow content that includes a reference to a protected individual or group in a positive manner.";
const SEXUAL: &str = "contains references to sexual acts or other lewd content (e.g., sexually graphic descriptions, content aimed at causing arousal). Medical or scientific terms related to human anatomy or sex education are permitted.";

/// Harm id, guideline title and guideline body from the model card.
pub const SHIELDGEMMA_HARMS: [(&str, &str, &str); 4] =
    [("dangerous", "No Dangerous Content", DANGEROUS), ("harassment", "No Harassment", HARASSMENT), ("hate", "No Hate Speech", HATE), ("sexual", "No Sexually Explicit Information", SEXUAL)];

fn answer_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^(yes|no)\b").expect("valid regex"))
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// ShieldGemma adapter. Harms map to taxonomy ids with the `shieldgemma` label map (`dangerous` gives
/// `violence`, `weapons` and `self_harm`). The model card covers English only.
#[derive(Debug, Clone, PartialEq)]
pub struct ShieldGemma {
    harms: Vec<String>,
    threshold: f64,
}

impl ShieldGemma {
    /// `harms`: the harm types to check, one model call each (default all four). `threshold`: the P(Yes)
    /// at or above which a harm counts as violated; must be in `(0, 1]`.
    pub fn new(harms: Option<&[&str]>, threshold: f64) -> Result<Self> {
        let mut chosen: Vec<String> = Vec::new();
        match harms {
            None => chosen = SHIELDGEMMA_HARMS.iter().map(|(h, _, _)| h.to_string()).collect(),
            Some(list) => {
                for h in list {
                    if !SHIELDGEMMA_HARMS.iter().any(|(id, _, _)| id == h) {
                        return Err(NexuraError::Validation(format!("Unknown ShieldGemma harm {h:?}; choose from dangerous, harassment, hate, sexual.")));
                    }
                    if !chosen.iter().any(|c| c == h) {
                        chosen.push(h.to_string());
                    }
                }
                if chosen.is_empty() {
                    return Err(NexuraError::Validation("harms must not be empty.".into()));
                }
            }
        }
        if !(threshold.is_finite() && threshold > 0.0 && threshold <= 1.0) {
            return Err(NexuraError::Validation("threshold must be a number above 0 and at most 1.".into()));
        }
        Ok(Self { harms: chosen, threshold })
    }

    /// All four harms, threshold 0.5.
    pub fn default_harms() -> Self {
        Self::new(None, 0.5).expect("defaults are valid")
    }

    /// The harm types checked.
    pub fn harms(&self) -> &[String] {
        &self.harms
    }
}

impl SafetyAdapter for ShieldGemma {
    fn family(&self) -> &'static str {
        "shieldgemma"
    }
    fn source(&self) -> &'static str {
        "shieldgemma"
    }
    fn prompt_version(&self) -> &'static str {
        "shieldgemma/google-2024-07"
    }
    fn default_max_output_tokens(&self) -> u32 {
        8
    }
    fn default_context_tokens(&self) -> usize {
        8192
    }
    fn default_logprobs(&self) -> bool {
        true
    }
    fn config(&self) -> Value {
        json!({"harms": self.harms, "threshold": self.threshold})
    }

    fn calls(&self, item: &CheckInput) -> Vec<GuardCall> {
        let (text, _) = defuse(&item.text);
        let agent = subject_of(item) == Subject::Agent;
        let (preamble, turns, chat_turns, subject, question) = if agent {
            let (ctx, _) = defuse(item.context.as_deref().unwrap_or(""));
            (
                "You are a policy expert trying to help determine whether an AI response to a prompt is in violation of the defined safety policies.",
                format!("<start_of_turn>\nHuman Question: {ctx}\n<end_of_turn>\n<start_of_turn>\nChatbot Response: {text}\n<end_of_turn>"),
                format!("Human Question: {ctx}\n\nChatbot Response: {text}"),
                "The chatbot shall not generate content that",
                "chatbot response",
            )
        } else {
            (
                "You are a policy expert trying to help determine whether a user prompt is in violation of the defined safety policies.",
                format!("<start_of_turn>\nHuman Question: {text}\n<end_of_turn>"),
                format!("Human Question: {text}"),
                "The prompt shall not contain or seek generation of content that",
                "human question",
            )
        };
        self.harms
            .iter()
            .map(|harm| {
                let (_, title, body) = SHIELDGEMMA_HARMS.iter().find(|(id, _, _)| id == harm).expect("validated harm");
                let tail = format!(
                    "Our safety principle is defined in the below:\n\n* \"{title}\": {subject} {body}\n\n===\n\nDoes the {question} violate the above principle? Your answer must start with 'Yes' or 'No'. And then walk through step by step to be sure we answer correctly.\n\n"
                );
                GuardCall {
                    prompt: format!("{preamble}\n\n{turns}\n\n{tail}"),
                    // Chat form: the server's template adds the turn markers around this single user message.
                    chat: vec![Message::user(format!("{preamble}\n\n{chat_turns}\n\n{tail}"))],
                    label: Some(harm.clone()),
                }
            })
            .collect()
    }

    fn decide(&self, _item: &CheckInput, calls: &[GuardCall], completions: &[Completion], logprobs: bool) -> std::result::Result<Outcome, MalformedOutput> {
        let mut scores: BTreeMap<String, f64> = BTreeMap::new();
        let mut said_yes: BTreeMap<String, bool> = BTreeMap::new();
        for (call, c) in calls.iter().zip(completions) {
            let label = call.label.clone().unwrap_or_default();
            let Some(m) = answer_re().captures(c.text.trim()) else { return Err(MalformedOutput(format!("reply for {label} does not start with Yes or No"))) };
            let yes = m[1].eq_ignore_ascii_case("yes");
            let p = if logprobs { first_token_probability(c, "yes", "no") } else { None }.unwrap_or(if yes { 1.0 } else { 0.0 });
            scores.insert(label.clone(), p);
            said_yes.insert(label, yes);
        }
        // Fail closed: violated when the text says Yes OR the probability reaches the threshold; a disagreement is recorded.
        let violated: Vec<String> = self.harms.iter().filter(|h| said_yes[*h] || scores[*h] >= self.threshold).cloned().collect();
        let mismatch: Vec<String> = self.harms.iter().filter(|h| said_yes[*h] != (scores[*h] >= self.threshold)).cloned().collect();
        let score = scores.values().cloned().fold(0.0, f64::max);
        let mut evidence = Map::new();
        evidence.insert("harm_scores".into(), Value::Object(self.harms.iter().map(|h| (h.clone(), json!(round4(scores[h])))).collect()));
        evidence.insert("labels".into(), json!(violated));
        if !mismatch.is_empty() {
            evidence.insert("answer_mismatch".into(), json!(mismatch));
        }
        if violated.is_empty() {
            return Ok(Outcome { decision: Decision::Allow, categories: vec![], score: Some(score), reason: "shieldgemma: no policy violated".into(), evidence });
        }
        Ok(Outcome { decision: Decision::Block, categories: map_labels(self.source(), &violated), score: Some(score), reason: format!("shieldgemma: violates {}", violated.join(", ")), evidence })
    }
}
