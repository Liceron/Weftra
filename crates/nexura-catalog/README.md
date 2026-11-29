# nexura-catalog

Model catalog for Nexura: context windows, capabilities and prices for thousands of models, with
`get_model_info`, the `supports_*` helpers and cost calculation. No network access: the data is
embedded, or loaded from a file or a JSON string you provide.

```rust
use nexura_catalog::{Capability, Catalog};
use nexura_core::Usage;

let cat = Catalog::bundled();                       // ~7,200 rows, parsed once
let info = cat.get_model_info("gpt-4o", None).unwrap();
assert!(cat.supports_function_calling("gpt-4o", Some("openai")));
let cost = cat.cost_for("gpt-4o", Some("openai"), &Usage::new(1000, 500)).unwrap();
println!("{} USD", cost.total_cost);

let mut mine = Catalog::bundled().clone();          // register custom models and prices
mine.register_json_str(r#"{"acme/x": {"litellm_provider": "acme", "mode": "chat",
    "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6}}"#).unwrap();
let table = mine.to_price_table();                  // nexura_llm::pricing::PriceTable
```

## Features

- `bundled` (default): embeds `data/model_prices_and_context_window.json` (about 5 MB). Without it
  use `Catalog::from_path` / `from_json_str`.
- `ModelRow`: typed optional fields for common keys (tokens, rates, `supports_*`, provider, mode,
  deprecation, endpoints, modalities, tpm/rpm) and a flattened `extra` map so unknown keys survive a
  round trip. `ModelRow::rate` implements the key grammar `{base}[_above_Nk_tokens][_{tier}]`.
- `Catalog`: load, `insert`, `register` (merge), `merge`,
  case-insensitive `get`, `lookup`, `providers`, `models_by_provider`, `models_for_mode`.
- `get_model_info(model, provider)` returning `ModelInfo` . Lookup order is
  documented in the `lookup` module (spec 06 section 5.5).
- Three-valued capabilities: `capability()` returns `Some(true)`, `Some(false)` or `None`
  (unknown); `supports_*()` are true only for an explicit true, with the bare-name fallback of
  `supports_factory`. Also `get_max_tokens`.
- Cost: `cost_for` / `cost_for_with` give a `CostBreakdown` (input, cache read, cache write, output,
  reasoning, per-request). Cache tokens are priced separately and removed from the uncached
  prompt cost; bands above N k prompt tokens use a strict `>` (inclusive for xai); service tiers
  (`flex`, `priority`, `batches`) fall back to the standard rate; Dashscope `tiered_pricing` is
  all-or-nothing; embeddings charge input only. Unknown or unpriced models return `None`. Helpers:
  `rerank_cost`, `image_cost`, `per_second_cost`.
- `to_price_table()` / `From<&Catalog> for PriceTable` so budget and ledger code in `nexura-llm`
  can use catalogue prices. Tiered and service-tier prices collapse to the base tier there;
  `Catalog::cost_for` is the authoritative calculator.

## Verified

Unit tests cover the lookup order, three-valued flags, every cost branch with hand-computed
expectations, tier boundaries, unknown model to `None`, extra-key round trip, the `PriceTable`
conversion, and the bundled data (parses, more than 7,000 rows, `gpt-4o`, a Bedrock and a Vertex
embedding model, a banded Claude row).

## Not implemented

Off-peak windows, regional / FedRAMP / Vertex-endpoint uplift multipliers, per-modality
(audio/image/video) token meters, character-priced legacy rows in `cost_for`, web-search and tool
fees, discounts and margins, provider-reported cost overrides, rule-based capability
generalisation, provider config `provider_info` in the capability fallback, and `get_llm_provider`
(the provider is the explicit argument or the `provider/` prefix of the model string). Rows whose
numeric fields are not numbers (or numeric strings) are rejected at load time.

## Data and licence

`data/model_prices_and_context_window.json` is an unmodified copy from LiteLLM
(github.com/BerriAI/litellm, commit 3fa4bbac), MIT licensed, Copyright (c) 2023 Berri AI. The MIT
notice is reproduced in the repository's `THIRD_PARTY.md`. The Rust code is original.
