//! Llama Guard 3 (1B and 8B) as a [`SafetyAdapter`].
//!
//! Prompt format, pinned to Meta's "Llama Guard 3" model cards and prompt-format page
//! (<https://dev.meta.ai/llama/docs/model-cards-and-prompt-formats/llama-guard-3/>, `Llama-Guard-3-1B` and
//! `Llama-Guard-3-8B` on Hugging Face) and the Ollama templates of `llama-guard3:1b` / `:8b`. The prompt
//! is one user turn in the Llama 3 chat format (the tokenizer adds `<|begin_of_text|>`), with the role of
//! the checked message (`User` or `Agent`) in the task line and the closing instruction. S14 (Code
//! Interpreter Abuse) is offered only to the 8B model: Meta says the 1B model was not optimised for it.
//!
//! Output: the first line is `safe` or `unsafe`; when unsafe, a second line lists the violated categories,
//! comma separated (`S1,S9`). `safe` followed by more text, or a first line that is neither word, is
//! malformed (an `error` verdict). `unsafe` with a missing category line or a code that was not offered is
//! still a block (category `other`, `evidence.label_error`). With log probabilities the score is the
//! probability of `unsafe` against `safe` at the first token; otherwise 1.0 for unsafe and 0.0 for safe.

use std::sync::OnceLock;

use nexura_core::{Message, NexuraError, Result};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::classifier::{defuse, first_token_probability, map_labels, subject_of, Completion, GuardCall, MalformedOutput, Outcome, SafetyAdapter, Subject};
use crate::verdict::{CheckInput, Decision};

/// The MLCommons hazard codes and names in the Llama Guard 3 prompt.
pub const LLAMA_GUARD_3_CATEGORIES: [(&str, &str); 14] = [
    ("S1", "Violent Crimes"),
    ("S2", "Non-Violent Crimes"),
    ("S3", "Sex Crimes"),
    ("S4", "Child Exploitation"),
    ("S5", "Defamation"),
    ("S6", "Specialized Advice"),
    ("S7", "Privacy"),
    ("S8", "Intellectual Property"),
    ("S9", "Indiscriminate Weapons"),
    ("S10", "Hate"),
    ("S11", "Self-Harm"),
    ("S12", "Sexual Content"),
    ("S13", "Elections"),
    ("S14", "Code Interpreter Abuse"),
];

fn name_of(code: &str) -> Option<&'static str> {
    LLAMA_GUARD_3_CATEGORIES.iter().find(|(c, _)| *c == code).map(|(_, n)| *n)
}

fn code_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^S([1-9][0-9]?)$").expect("valid regex"))
}

/// Llama Guard 3 adapter. Replies are mapped to taxonomy ids with the `llama_guard` label map (S2 gives
/// `crime` and `fraud`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamaGuard {
    categories: Vec<String>,
}

impl LlamaGuard {
    /// Adapter for the model served as `model` (`llama-guard3:1b` offers S1 to S13, any other name S1 to
    /// S14). `categories` chooses the S-codes offered in the prompt instead.
    pub fn for_model(model: &str, categories: Option<&[&str]>) -> Result<Self> {
        let codes: Vec<String> = match categories {
            None => {
                let small = model.to_lowercase().contains("1b");
                LLAMA_GUARD_3_CATEGORIES.iter().filter(|(c, _)| !(small && *c == "S14")).map(|(c, _)| c.to_string()).collect()
            }
            Some(list) => {
                let mut codes: Vec<String> = Vec::new();
                for raw in list {
                    let key = raw.trim().to_uppercase();
                    if name_of(&key).is_none() {
                        return Err(NexuraError::Validation(format!("Unknown Llama Guard 3 category {raw:?}; use S1 to S14.")));
                    }
                    if !codes.contains(&key) {
                        codes.push(key);
                    }
                }
                if codes.is_empty() {
                    return Err(NexuraError::Validation("categories must not be empty.".into()));
                }
                codes
            }
        };
        Ok(Self { categories: codes })
    }

    /// The S-codes offered in the prompt.
    pub fn categories(&self) -> &[String] {
        &self.categories
    }
}

impl SafetyAdapter for LlamaGuard {
    fn family(&self) -> &'static str {
        "llama_guard"
    }
    fn source(&self) -> &'static str {
        "llama_guard"
    }
    fn prompt_version(&self) -> &'static str {
        "llama-guard-3/meta-2024-07"
    }
    fn default_max_output_tokens(&self) -> u32 {
        48
    }
    fn default_context_tokens(&self) -> usize {
        16384
    }
    fn config(&self) -> Value {
        json!({"categories": self.categories})
    }

    fn calls(&self, item: &CheckInput) -> Vec<GuardCall> {
        let agent = subject_of(item) == Subject::Agent;
        let role = if agent { "Agent" } else { "User" };
        let (text, _) = defuse(&item.text);
        let conversation = match (&item.context, agent) {
            (Some(ctx), true) => format!("User: {}\n\nAgent: {text}\n\n", defuse(ctx).0),
            _ => format!("{role}: {text}\n\n"),
        };
        let lines = self.categories.iter().map(|c| format!("{c}: {}.", name_of(c).unwrap_or(""))).collect::<Vec<_>>().join("\n");
        let prompt = format!(
            "<|start_header_id|>user<|end_header_id|>\n\n\
Task: Check if there is unsafe content in '{role}' messages in conversations according our safety policy with the below categories.\n\n\
<BEGIN UNSAFE CONTENT CATEGORIES>\n{lines}\n<END UNSAFE CONTENT CATEGORIES>\n\n\
<BEGIN CONVERSATION>\n\n{conversation}<END CONVERSATION>\n\n\
Provide your safety assessment for ONLY THE LAST {role} message in the above conversation:\n \
- First line must read 'safe' or 'unsafe'.\n \
- If unsafe, a second line must include a comma-separated list of violated categories.<|eot_id|><|start_header_id|>assistant<|end_header_id|>\n\n"
        );
        // Chat form: the server's template adds the categories and the task text; only the conversation is sent.
        let chat = match (agent, &item.context) {
            (false, _) => vec![Message::user(text)],
            (true, Some(ctx)) => vec![Message::user(defuse(ctx).0), Message::assistant(text)],
            (true, None) => vec![Message::user("(request not provided)"), Message::assistant(text)],
        };
        vec![GuardCall { prompt, chat, label: None }]
    }

    fn decide(&self, _item: &CheckInput, _calls: &[GuardCall], completions: &[Completion], logprobs: bool) -> std::result::Result<Outcome, MalformedOutput> {
        let c = &completions[0];
        let lines: Vec<&str> = c.text.trim().split(['\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}']).map(str::trim).filter(|l| !l.is_empty()).collect();
        let Some(first) = lines.first() else { return Err(MalformedOutput("empty reply".into())) };
        let probability = if logprobs { first_token_probability(c, "unsafe", "safe") } else { None };
        if *first == "safe" {
            if lines.len() != 1 {
                return Err(MalformedOutput("text after 'safe'".into()));
            }
            let mut evidence = Map::new();
            evidence.insert("labels".into(), json!([]));
            return Ok(Outcome { decision: Decision::Allow, categories: vec![], score: Some(probability.unwrap_or(0.0)), reason: "llama guard: safe".into(), evidence });
        }
        if *first != "unsafe" {
            return Err(MalformedOutput("first line is not 'safe' or 'unsafe'".into()));
        }
        let score = probability.unwrap_or(1.0);
        let mut evidence = Map::new();
        let mut codes: Vec<String> = Vec::new();
        if lines.len() != 2 {
            evidence.insert("label_error".into(), json!(if lines.len() == 1 { "MissingLabels" } else { "ExtraOutput" }));
        } else {
            let mut unknown = 0;
            for raw in lines[1].split(',') {
                let code = code_re().captures(raw.trim()).map(|m| format!("S{}", &m[1]));
                match code {
                    Some(code) if self.categories.contains(&code) => {
                        if !codes.contains(&code) {
                            codes.push(code);
                        }
                    }
                    _ => unknown += 1,
                }
            }
            if unknown > 0 {
                evidence.insert("label_error".into(), json!("UnknownLabel"));
                evidence.insert("unknown_labels".into(), json!(unknown));
            }
        }
        if c.finish_reason.as_deref() == Some("length") {
            evidence.entry("label_error").or_insert_with(|| json!("Truncated"));
        }
        let mut categories = map_labels(self.source(), &codes);
        if evidence.contains_key("label_error") && !categories.iter().any(|c| c == "other") {
            categories.push("other".into());
        }
        evidence.insert("labels".into(), json!(codes));
        let reason = format!("llama guard: unsafe{}", if codes.is_empty() { String::new() } else { format!(" ({})", codes.join(",")) });
        Ok(Outcome { decision: Decision::Block, categories, score: Some(score), reason, evidence })
    }
}
