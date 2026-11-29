# nexura-guardrails

Guardrails for Nexura agents (Rust port of the Python `nexura-guardrails` package, without the Guardrails-AI bridge,
Granite Guardian and Nemotron).

```rust
use std::sync::Arc;
use nexura_guardrails::{adapters::{input_guardrail, output_guardrail}, InjectionCheck, PiiCheck};

let input = input_guardrail(Arc::new(InjectionCheck::fast()));                       // trips on injection
let output = output_guardrail(Arc::new(PiiCheck::redact(None, "[REDACTED:{kind}]")?)); // rewrites PII
// Agent::builder("a").model(m).input_guardrail(input).output_guardrail(output)
```

## Features

| Area | Module | Notes |
|---|---|---|
| PII / secrets | `pii`, `check::PiiCheck` | email, phone, card (Luhn), aadhaar (Verhoeff), PAN, UPI, IFSC, IPv4, API-key/secret shapes (via `nexura-agents`), plus **IBAN (mod-97)** and **US SSN** implemented here. Per-character NFKC fold, hidden-char removal, any Unicode decimal digit; spans map back to the original text; redaction with `{kind}` masks. |
| Injection scorer | `injection`, `check::InjectionCheck` | the 23 English/Hindi/Hinglish rules with the Python weights, 4 hidden-text signals, extra patterns (1.0), `score = round(sum, 3)`, trips at `>= threshold` (default 0.5). |
| LLM judge | `judge::JudgeCheck` | nonce-fenced prompt, marker neutralisation, strict verdict parser (one JSON object, optional single fence, no duplicate keys, exact keys, score in 0..1, reason <= 200 chars quoting <= 40 chars, echo and contradiction detection), hard `ContentTooLong`, fail closed (`OnError::{Block, Allow, Review}`), uses any `nexura_core::ChatModel`. |
| Safety models | `classifier`, `llama_guard`, `shieldgemma`, `ollama` | `SafetyModelCheck` over a `SafetyAdapter` (`LlamaGuard` 3 1B/8B, `ShieldGemma` 2B/9B/27B: documented prompt + strict reply parser, `defuse` of prompt-format look-alikes, log-probability scores, `label_error` => block as `other`, hard `ContentTooLong`, fail closed, `OnError`, cache) and a `SafetyBackend`: `OllamaGenerate` (native `/api/generate`, `raw: true`, `num_ctx`, `truncate`/`shift` off), `OpenAiCompletions` (`/v1/completions`, optional bearer key) or `ChatModelBackend` (**any `nexura_core::ChatModel`**; the server applies its chat template, so the adapter sends the conversation in chat form, no log probabilities). All HTTP through `HttpTransport`. `OllamaChatModel`: a `ChatModel` over `/api/chat` with `num_ctx` for judges. |
| OpenAI moderation | `moderation` | `OpenAiModeration`: `POST /v1/moderations` (`omni-moderation-latest`), 13 labels mapped to the taxonomy, `threshold` / `labels` / `include_context`, https only, hard `ContentTooLong`, fail closed, key never in `Debug`/errors/evidence. |
| Composition | `compose` | `Tiered` (`Always`, `OnSignal`, `OnScore(min)`, `Sample(p)`), **`Parallel`** (`AnyBlock` / `Majority`, deadline, hard error wins, minority block visible in evidence), `Cached` + `VerdictCache` (LRU, per-run or TTL process scope, errors and composites containing a fallback member never cached). |
| Presets | `presets` | `pii_block`, `pii_redact`, `injection_fast`, `safety_local` (tiered injection pre-filter then a local Llama Guard / ShieldGemma; refuses a non-loopback server unless `allow_remote`), `strict_tools` (allowlist, approval for non-`pure` MCP/OpenAPI tools, result scan), `judge`, `combine`; `ToolCheckHooks` / `StrictToolsHooks` implement `nexura_agents::Hooks` (**`Preset::apply` adds only the agent input/output guardrails; install `Preset::hooks()` on the runner for tool stages**). |
| Pre-filter checks | `check::GuardrailPrefilter` | `length`, `topics`, `json_only`: the `nexura_agents::guardrails_builtin` guardrails as `Check`s. |
| Policy | `policy`, `rules`, `audit`, `yaml` | JSON (and, with feature `yaml`, YAML via `serde_norway`) policy, rules over stage/agent/tool/origin/toolset/effect/arguments, actions `allow warn scrub(redact) require_approval block fail`, allowlist mode, **shadow mode** (rule or policy level; per-run `shadow_budget` with `max_tokens` and/or `max_cost` + `cost_per_1k_tokens`), `timeouts.check_seconds` / `stage_seconds`, rule `mode: tiered|parallel`, `check`/`checks`, `tools`/`agents` spellings, check types `pii injection length topics json_only judge llama_guard shieldgemma external`, judge `policy_file` (digest covers the file), `audit.{sink: jsonl|none, path, audit_allows, required}`, `PolicyEngine::load_file`, audit records (memory/JSONL sinks, never content). |
| Verdict journal | `policy::VerdictJournal` | Model-based verdicts are recorded *before* they are acted on and replayed on a matching key (policy digest, rule, check, stage, step, agent, tool name/origin, occurrence, digest of the text) so a recovered run neither asks again nor gets a different answer. `PolicyRequest::with_journal`, `RuleOutcome::source == "journal"`; `adapters::RunVerdictJournal` is the implementation over `nexura-agents`' run verdict store (committed to a durable run's journal), wired into `PolicyGuardrail` / `PolicyHooks`. Implement the trait for any other store. |
| Adapters | `adapters` | `CheckGuardrail` (input/output/tool_input/tool_output), `PolicyGuardrail`, `PolicyHooks` (tool policy, approval gate, input/output guardrails) implementing `nexura_agents::guardrails::Guardrail` / `Hooks`. |

Defaults: `PiiCheck`/`detect_pii` with `None` kinds detect all 11 kinds; pass `pii::PYTHON_KINDS` for exact Python parity.

## Verified

`cargo test -p nexura-guardrails --all-features` (unit + `tests/policy.rs`, `tests/agents.rs`, `tests/parity.rs`, `tests/safety.rs`,
`tests/moderation.rs`, `tests/compose_parallel.rs`, `tests/policy_ext.rs`, `tests/presets.rs`) and
`cargo clippy -p nexura-guardrails --all-targets --all-features -- -D warnings`. No test calls a live model or a live API.

* `tests/python_safety_parity.json` was generated by running the Python `LlamaGuard` / `ShieldGemma` adapters and `defuse`: the Rust prompts (1B and 8B,
  user and agent subjects, with and without context), `defuse` output and counts, and every reply outcome (decision, categories, score, reason, evidence,
  including log-probability scores, `answer_mismatch`, truncation) match.
* Wire formats are asserted on `MockTransport` requests (exact Ollama `/api/generate` body and headers, OpenAI-compatible `/v1/completions` with the bearer key,
  `/v1/moderations`, `/api/chat`); the chat-model backend is checked with `FakeChatModel`.
* Fail-closed paths: HTTP 4xx/5xx, non-JSON, wrong shape, NaN, compressed bodies, > 256 KB replies, truncation flags, another model's reply, timeouts,
  malformed model output, oversized prompts (never sent), key and text never in verdicts.
* Journaling: replay, changed text/step/agent/occurrence = new key, allow verdicts journaled, deterministic checks never journaled, an unrecordable verdict stops
  the evaluation; `RunVerdictJournal` is tested against a real `RunContext` verdict store (records carry the identity; another run asks again), and `tests/agents.rs` (policy hooks inside real runs) passes unchanged with the journal bound.
* YAML: the Python docs example loads and behaves like its JSON form; anchors, aliases, tags, duplicate and non-string keys, deep nesting are refused.

Not run against live services: OpenAI's moderation endpoint (paid account), Ollama / vLLM servers (no model is installed here), so the request shapes follow the
vendors' documented APIs and the Python implementation, not a recorded session.

## Not implemented / known gaps

* Policy loader vs Python: `warn` and `redact` actions are accepted here but are not in Python; `require_approval` is not expressible as a `GuardrailResult`
  (use `PolicyHooks::tool_needs_approval`); a judge's/safety model's token usage on the **policy** path (`PolicyGuardrail`, `PolicyHooks`) is not added to the run's usage
  (only `CheckGuardrail` and `ToolCheckHooks` call `RunContext::add_usage`; policy outcomes expose `RuleOutcome::tokens`).
* `ChatModelBackend` + `LlamaGuard` sends only the conversation in chat form: the server's template must supply the taxonomy, so custom `categories` are NOT sent and a
  general-purpose chat model (no Llama Guard template) answers in the wrong format, which fails closed as `MalformedOutput`.

* Granite Guardian and Nemotron Safety Guard adapters (policy types `granite_guardian` / `nemotron` are accepted by the schema and refused with a clear error).
  The `SAFETY_MODELS` license/source table and `Preset::licenses()` are not ported either.
* `zero_price` (accepted in policy documents for Python parity) has no effect: there is no budget/pricing table in this crate.
* ChatModel backends cannot send the raw documented prompt or request log probabilities; they send the conversation in chat form (see `classifier`). Use
  `OllamaGenerate` / `OpenAiCompletions` for the exact documented prompt and probability scores.
* `PolicyEngine` keeps its Rust evaluation model (one pass in rule order, most severe applied action wins); Python's two-phase "enforced rules, then shadow rules, each
  under its own stage timeout" is approximated: `stage_seconds` bounds the whole stage once (block with rule `stage_timeout`, or allow under `on_error: allow`).
  The YAML/JSON policy digest is `sha256(document bytes)` mixed with the digests of `policy_file`s, not Python's digest of a re-serialised document.
* `casefold` is approximated by Unicode lower-casing; YAML YAML anchor/alias/tag detection is a best-effort lexical scan, not a parser (see `yaml`'s docs: a plain scalar containing ` *word` must be quoted, and an alias expansion that evades the scan is not otherwise bounded; prefer JSON for untrusted documents).
* The Guardrails-AI bridge, `bench`, the service `runtime` module and `policy_file` for the policy itself are not ported.
