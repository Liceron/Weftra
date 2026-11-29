//! # nexura-guardrails
//!
//! Guardrails for Nexura agents: deterministic pre-filters (PII and secrets with redaction,
//! prompt-injection scoring), an LLM judge, safety-model classifiers (Llama Guard 3, ShieldGemma) and OpenAI moderation,
//! all failing closed, tiered/parallel/cached composition, a JSON policy
//! engine with shadow mode and audit records, and adapters that implement
//! `nexura_agents::guardrails::Guardrail` / `Hooks`.
//!
//! ```no_run
//! use std::sync::Arc;
//! use nexura_guardrails::{adapters::{input_guardrail, output_guardrail}, PiiCheck, InjectionCheck};
//!
//! let input = input_guardrail(Arc::new(InjectionCheck::fast()));
//! let output = output_guardrail(Arc::new(PiiCheck::redact(None, "[REDACTED:{kind}]").unwrap()));
//! // agent_builder.input_guardrail(input).output_guardrail(output)
//! # let _ = (input, output);
//! ```

#![warn(missing_docs)]

pub mod adapters;
pub mod audit;
pub mod check;
pub mod classifier;
pub mod compose;
pub mod guard_http;
pub mod injection;
pub mod judge;
pub mod labels;
pub mod llama_guard;
pub mod moderation;
pub mod ollama;
pub mod pii;
pub mod policy;
pub mod presets;
pub mod rules;
pub mod shieldgemma;
pub mod verdict;
#[cfg(feature = "yaml")]
pub mod yaml;

pub use adapters::{CheckGuardrail, GuardStage, OnBlock, OnCheckError, PolicyGuardrail, PolicyHooks};
pub use audit::{AuditRecord, AuditSink, JsonlAuditSink, MemoryAuditSink};
pub use check::{run_check, Check, DynCheck, GuardrailPrefilter, InjectionCheck, PiiAction, PiiCheck};
pub use classifier::{ChatModelBackend, Completion, GuardCall, OpenAiCompletions, SafetyAdapter, SafetyBackend, SafetyModelCheck};
pub use compose::{Cached, Escalate, Parallel, ParallelMode, Tiered, VerdictCache};
pub use llama_guard::LlamaGuard;
pub use moderation::OpenAiModeration;
pub use ollama::{OllamaChatModel, OllamaGenerate};
pub use shieldgemma::ShieldGemma;
pub use injection::{score_injection, InjectionScore};
pub use judge::{parse_verdict, JudgeCheck, OnError, PROMPT_VERSION};
pub use pii::{detect_pii, redact_pii, PiiFinding, ALL_KINDS};
pub use policy::{Action, JournalBinding, Mode, PolicyDecision, PolicyEngine, PolicyOptions, PolicyRequest, RuleOutcome, ShadowBudget, VerdictJournal};
pub use rules::{PolicyError, ToolFacts};
pub use verdict::{CheckInput, Decision, Role, Stage, Verdict};
