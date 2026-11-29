//! [`Catalog`]: the set of rows, loading, overriding and lookup.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::error::CatalogError;
use crate::lookup;
use crate::row::ModelRow;

/// The model catalogue: rows keyed by the provider's spelling of the model id.
///
/// Load the bundled LiteLLM data with [`Catalog::bundled`] (feature `bundled`), or your own from a
/// file or string. Register custom models with [`register`](Self::register) /
/// [`insert`](Self::insert). Lookups ([`get`](Self::get), [`lookup`](Self::lookup)) are
/// case-insensitive.
#[derive(Clone, Default)]
pub struct Catalog {
    rows: BTreeMap<String, ModelRow>,
    /// lowercase key -> original keys (more than one when keys differ only by case).
    index: BTreeMap<String, Vec<String>>,
    sample_spec: Option<Value>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalog").field("rows", &self.rows.len()).finish()
    }
}

#[cfg(feature = "bundled")]
const BUNDLED_JSON: &str = include_str!("../data/model_prices_and_context_window.json");

impl Catalog {
    /// An empty catalogue.
    pub fn new() -> Self {
        Self::default()
    }

    /// The bundled LiteLLM catalogue (parsed once, shared for the life of the process).
    ///
    /// # Panics
    /// Never in a released build: a unit test guarantees the embedded data parses.
    #[cfg(feature = "bundled")]
    pub fn bundled() -> &'static Catalog {
        static CELL: std::sync::OnceLock<Catalog> = std::sync::OnceLock::new();
        CELL.get_or_init(|| Catalog::from_json_str(BUNDLED_JSON).expect("bundled catalogue parses"))
    }

    /// Parse a catalogue from JSON text (an object of `key -> row`; `sample_spec` is kept aside).
    pub fn from_json_str(json: &str) -> Result<Self, CatalogError> {
        let value: Value = serde_json::from_str(json).map_err(|e| CatalogError::Json(e.to_string()))?;
        Self::from_value(value)
    }

    /// Parse a catalogue from an already parsed JSON value.
    pub fn from_value(value: Value) -> Result<Self, CatalogError> {
        let Value::Object(map) = value else {
            return Err(CatalogError::Json("top level must be an object".into()));
        };
        let mut cat = Catalog::new();
        for (key, v) in map {
            if key == "sample_spec" {
                cat.sample_spec = Some(v);
                continue;
            }
            let row = ModelRow::from_value(v).map_err(|e| CatalogError::BadRow { key: key.clone(), message: e.to_string() })?;
            cat.insert(key, row);
        }
        Ok(cat)
    }

    /// Load a catalogue from a JSON file on disk.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| CatalogError::Io { path: path.to_path_buf(), message: e.to_string() })?;
        Self::from_json_str(&text)
    }

    /// Serialise the whole catalogue (rows plus `sample_spec` if one was loaded) to a JSON value.
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        if let Some(s) = &self.sample_spec {
            m.insert("sample_spec".into(), s.clone());
        }
        for (k, r) in &self.rows {
            m.insert(k.clone(), r.to_value());
        }
        Value::Object(m)
    }

    /// Number of rows (excluding `sample_spec`).
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True when there are no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Iterate `(key, row)` in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ModelRow)> {
        self.rows.iter().map(|(k, r)| (k.as_str(), r))
    }

    /// Add or replace a row under `key`.
    pub fn insert(&mut self, key: impl Into<String>, row: ModelRow) {
        let key = key.into();
        let slot = self.index.entry(key.to_lowercase()).or_default();
        if !slot.contains(&key) {
            slot.push(key.clone());
        }
        self.rows.insert(key, row);
    }

    /// Remove a row by exact key.
    pub fn remove(&mut self, key: &str) -> Option<ModelRow> {
        let row = self.rows.remove(key)?;
        let lower = key.to_lowercase();
        if let Some(slot) = self.index.get_mut(&lower) {
            slot.retain(|k| k != key);
            if slot.is_empty() {
                self.index.remove(&lower);
            }
        }
        Some(row)
    }

    /// Register or update a model the way `litellm.register_model` does: `patch` is a JSON object
    /// whose keys are overlaid on the existing row (or form a new row).
    pub fn register(&mut self, key: &str, patch: Value) -> Result<(), CatalogError> {
        let Value::Object(patch) = patch else {
            return Err(CatalogError::BadRow { key: key.into(), message: "row must be a JSON object".into() });
        };
        let mut merged = match self.rows.get(key).map(ModelRow::to_value) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        for (k, v) in patch {
            merged.insert(k, v);
        }
        let row = ModelRow::from_value(Value::Object(merged)).map_err(|e| CatalogError::BadRow { key: key.into(), message: e.to_string() })?;
        self.insert(key, row);
        Ok(())
    }

    /// [`register`](Self::register) many models from a JSON object text (`{"my-model": {...}}`).
    pub fn register_json_str(&mut self, json: &str) -> Result<(), CatalogError> {
        let v: Value = serde_json::from_str(json).map_err(|e| CatalogError::Json(e.to_string()))?;
        let Value::Object(map) = v else {
            return Err(CatalogError::Json("top level must be an object".into()));
        };
        for (k, row) in map {
            if k != "sample_spec" {
                self.register(&k, row)?;
            }
        }
        Ok(())
    }

    /// Merge another catalogue in: its rows replace rows with the same key (whole-row override).
    pub fn merge(&mut self, other: Catalog) {
        for (k, r) in other.rows {
            self.insert(k, r);
        }
    }

    /// Row stored under exactly `key`, case-insensitively (exact case preferred).
    pub fn get(&self, key: &str) -> Option<&ModelRow> {
        self.get_key(key).map(|(_, r)| r)
    }

    /// `(stored key, row)` for `key`, case-insensitively (exact case preferred).
    pub fn get_key(&self, key: &str) -> Option<(&str, &ModelRow)> {
        if let Some((k, r)) = self.rows.get_key_value(key) {
            return Some((k.as_str(), r));
        }
        let first = self.index.get(&key.to_lowercase())?.first()?;
        self.rows.get_key_value(first.as_str()).map(|(k, r)| (k.as_str(), r))
    }

    /// Like [`get_key`](Self::get_key) but only rows accepted by `ok`.
    pub(crate) fn get_key_where(&self, key: &str, ok: impl Fn(&ModelRow) -> bool) -> Option<(&str, &ModelRow)> {
        if let Some((k, r)) = self.rows.get_key_value(key) {
            if ok(r) {
                return Some((k.as_str(), r));
            }
        }
        self.index.get(&key.to_lowercase())?.iter().filter_map(|k| self.rows.get_key_value(k.as_str())).find(|(_, r)| ok(r)).map(|(k, r)| (k.as_str(), r))
    }

    /// Find the row for `model`, optionally for an explicit `provider`, following LiteLLM's
    /// `get_model_info` candidate order (see [`crate::lookup`] for the exact list). Returns the
    /// stored key and the row.
    pub fn lookup(&self, model: &str, provider: Option<&str>) -> Option<(&str, &ModelRow)> {
        lookup::resolve(self, model, provider)
    }

    /// All distinct `litellm_provider` values, sorted.
    pub fn providers(&self) -> Vec<&str> {
        let set: BTreeSet<&str> = self.rows.values().filter_map(|r| r.litellm_provider.as_deref()).collect();
        set.into_iter().collect()
    }

    /// Rows whose `litellm_provider` equals `provider` (case-insensitive), in key order.
    pub fn models_by_provider(&self, provider: &str) -> Vec<(&str, &ModelRow)> {
        self.iter().filter(|(_, r)| r.litellm_provider.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(provider))).collect()
    }

    /// Rows whose `mode` equals `mode` (case-insensitive), in key order.
    pub fn models_for_mode(&self, mode: &str) -> Vec<(&str, &ModelRow)> {
        self.iter().filter(|(_, r)| r.mode.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(mode))).collect()
    }
}
