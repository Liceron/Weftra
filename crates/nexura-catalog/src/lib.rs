//! Model catalogue: context windows, capabilities and per-token prices for thousands of models.
//!
//! The Rust equivalent of LiteLLM's `model_prices_and_context_window.json` with `get_model_info`,
//! the `supports_*` helpers and cost calculation. See the crate README.
//!
//! ```
//! use nexura_catalog::Catalog;
//! use nexura_core::Usage;
//!
//! let mut cat = Catalog::new();
//! cat.register_json_str(r#"{"my-model": {"litellm_provider": "acme", "mode": "chat",
//!     "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6}}"#).unwrap();
//! let cost = cat.cost_for("my-model", None, &Usage::new(1000, 500)).unwrap();
//! assert!((cost.total_cost - 0.002).abs() < 1e-12);
//! assert!(cat.cost_for("unknown-model", None, &Usage::new(1, 1)).is_none());
//! ```

mod capability;
mod catalog;
mod convert;
mod cost;
mod error;
mod info;
pub mod lookup;
mod row;

pub use capability::Capability;
pub use catalog::Catalog;
pub use cost::{CostBreakdown, CostOptions, cost_for_row};
pub use error::CatalogError;
pub use info::ModelInfo;
pub use row::{ModelRow, RateContext};

#[cfg(test)]
mod tests;
