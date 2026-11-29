//! Live conformance against a real Supabase project (or a local `supabase start` stack).
//! Ignored by default.
//!
//! Prerequisites: run `nexura_supabase::admin_sql()` once in the project's SQL editor (it installs
//! `nexura_ensure_collection` / `nexura_drop_collection`, executable by `service_role` only).
//!
//! Run with: `NEXURA_TEST_SUPABASE_URL=https://<ref>.supabase.co NEXURA_TEST_SUPABASE_KEY=<service key>
//! cargo test -p nexura-supabase -- --ignored`

use std::sync::Arc;

use nexura_core::VectorStore;
use nexura_supabase::{SupabaseConfig, SupabaseStore};
use nexura_vectorstores::conformance::{run_conformance_with, ConformanceOptions};

#[tokio::test]
#[ignore = "needs a live Supabase project: set NEXURA_TEST_SUPABASE_URL and NEXURA_TEST_SUPABASE_KEY"]
async fn live_conformance() {
    let (Ok(url), Ok(key)) = (std::env::var("NEXURA_TEST_SUPABASE_URL"), std::env::var("NEXURA_TEST_SUPABASE_KEY")) else {
        eprintln!("NEXURA_TEST_SUPABASE_URL / NEXURA_TEST_SUPABASE_KEY not set; skipping");
        return;
    };
    let store: Arc<dyn VectorStore> = Arc::new(SupabaseStore::new(SupabaseConfig::new(url, key).with_admin_rpc(true)));
    // Every capability is expressed by the PostgREST translation (jsonb paths, null-aware negation,
    // `cs` / `like` for Contains), so nothing is disabled. pgvector stores float4 exactly.
    let opts = ConformanceOptions {
        nested_metadata_filters: true,
        exists_filter: true,
        contains_on_metadata: true,
        null_metadata_values: true,
        ..ConformanceOptions::default()
    };
    run_conformance_with(store, opts).await.expect("conformance");
}
