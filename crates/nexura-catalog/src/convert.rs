//! Conversion of the catalogue into `nexura_llm`'s [`PriceTable`] so the existing budget and
//! ledger code can use catalogue prices.

use nexura_llm::pricing::{ModelPrice, PriceTable};

use crate::catalog::Catalog;

/// Where the converted prices come from, recorded in the table.
const SOURCE: &str = "litellm model_prices_and_context_window.json (MIT), via nexura-catalog";

impl Catalog {
    /// Convert to a [`PriceTable`] (prices per million tokens, keyed by the catalogue key).
    ///
    /// Rows with neither an input nor an output token price are skipped, as are rows whose prices
    /// are negative or not finite. A missing side becomes 0. The cache-read, cache-creation and
    /// reasoning rates, and the flat per-request fee, carry over.
    ///
    /// Tiered prices (`_above_Nk_tokens`, `tiered_pricing`, service-tier variants) are NOT
    /// representable in a `PriceTable`: they collapse to the base tier. For large prompts or
    /// non-standard tiers the table under-prices; [`Catalog::cost_for`] is the authoritative
    /// calculator.
    pub fn to_price_table(&self) -> PriceTable {
        let mut table = PriceTable::new("litellm-3fa4bbac", "", SOURCE);
        for (key, row) in self.iter() {
            if row.input_cost_per_token.is_none() && row.output_cost_per_token.is_none() {
                continue;
            }
            let per_m = |v: f64| v * 1_000_000.0;
            let mut p = ModelPrice::new(key, per_m(row.input_cost_per_token.unwrap_or(0.0)), per_m(row.output_cost_per_token.unwrap_or(0.0)));
            p.cached_input_per_million = row.cache_read_input_token_cost.map(per_m);
            p.cache_write_per_million = row.cache_creation_input_token_cost.map(per_m);
            p.reasoning_per_million = row.output_cost_per_reasoning_token.map(per_m);
            p.per_request = row.input_cost_per_request.unwrap_or(0.0);
            p.source = row.source.clone();
            // `insert` validates (finite, non-negative); skip rows that fail rather than abort.
            let _ = table.insert(p);
        }
        table
    }
}

impl From<&Catalog> for PriceTable {
    fn from(c: &Catalog) -> Self {
        c.to_price_table()
    }
}
