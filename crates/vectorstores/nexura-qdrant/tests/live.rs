//! Live conformance against a real Qdrant server. Ignored by default.
//!
//! Run with: `NEXURA_TEST_QDRANT_URL=http://127.0.0.1:6333 cargo test -p nexura-qdrant -- --ignored`

use std::sync::Arc;

use nexura_core::VectorStore;
use nexura_vectorstores::conformance::ConformanceOptions;
use nexura_qdrant::{QdrantConfig, QdrantStore};

#[tokio::test]
#[ignore = "needs a live Qdrant server: set NEXURA_TEST_QDRANT_URL"]
async fn live_conformance() {
    let Ok(url) = std::env::var("NEXURA_TEST_QDRANT_URL") else {
        eprintln!("NEXURA_TEST_QDRANT_URL not set; skipping");
        return;
    };
    let mut cfg = QdrantConfig::new(url);
    if let Ok(key) = std::env::var("NEXURA_TEST_QDRANT_API_KEY") {
        cfg = cfg.with_api_key(key);
    }
    let store: Arc<dyn VectorStore> = Arc::new(QdrantStore::new(cfg));
    // Qdrant L2-normalises vectors in Cosine collections, so `get` returns unit vectors.
    let opts = ConformanceOptions { exact_vectors_in_cosine: false, ..ConformanceOptions::default() };
    nexura_vectorstores::conformance::run_conformance_with(store, opts).await.expect("conformance");
}
