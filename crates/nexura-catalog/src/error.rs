//! Error type for catalogue loading and editing.

use std::path::PathBuf;

/// Failure while loading or editing a [`Catalog`](crate::Catalog).
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// The JSON text is not valid JSON or not an object at the top level.
    #[error("invalid catalog JSON: {0}")]
    Json(String),
    /// A row could not be turned into a [`ModelRow`](crate::ModelRow) (for example a price that is
    /// not a number).
    #[error("invalid catalog row '{key}': {message}")]
    BadRow {
        /// Catalogue key of the offending row.
        key: String,
        /// What was wrong.
        message: String,
    },
    /// The catalogue file could not be read.
    #[error("cannot read catalog file {path}: {message}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// OS error text.
        message: String,
    },
}
