//! Live conformance against a real Chroma server. Ignored by default.
//!
//! Run with: `NEXURA_TEST_CHROMA_URL=http://127.0.0.1:8000 cargo test -p nexura-chroma --test live -- --ignored --nocapture`
//! (`--nocapture` shows the skipped-case lines.)
//!
//! Chroma stores flat metadata and cannot filter on nested paths, `Exists`, `Contains` on
//! metadata, or null values (see the "Filters" section of this crate's README), so those capabilities are
//! turned off. Every other filter case still runs.

use std::sync::Arc;

use nexura_chroma::{ChromaConfig, ChromaStore};
use nexura_core::VectorStore;
use nexura_vectorstores::conformance::{run_conformance_with, ConformanceOptions};

#[tokio::test]
#[ignore = "needs a live Chroma server: set NEXURA_TEST_CHROMA_URL"]
async fn live_conformance() {
    let Ok(url) = std::env::var("NEXURA_TEST_CHROMA_URL") else {
        eprintln!("NEXURA_TEST_CHROMA_URL not set; skipping");
        return;
    };
    let store: Arc<dyn VectorStore> = Arc::new(ChromaStore::new(ChromaConfig::new(url)));
    let opts = ConformanceOptions {
        nested_metadata_filters: false,
        exists_filter: false,
        contains_on_metadata: false,
        null_metadata_values: false,
        ..ConformanceOptions::default()
    };
    run_conformance_with(store, opts).await.expect("conformance");
}
