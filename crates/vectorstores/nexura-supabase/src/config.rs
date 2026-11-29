//! Connection configuration.

use std::fmt;
use std::time::Duration;

/// Default Postgres schema exposed by PostgREST.
pub const DEFAULT_SCHEMA: &str = "public";

/// Where and how to reach a Supabase project. Keys are never shown by `Debug`.
#[derive(Clone)]
pub struct SupabaseConfig {
    /// Project URL without trailing slash, e.g. `https://abcd.supabase.co`. The REST API lives
    /// under `{url}/rest/v1`.
    pub url: String,
    /// Project API key, sent as the `apikey` header.
    pub api_key: String,
    /// Value for `Authorization: Bearer`. `None` sends the API key there too when it is a JWT
    /// (legacy `anon` / `service_role` keys start with `eyJ`); the newer `sb_publishable_` /
    /// `sb_secret_` keys are not JWTs and go only in `apikey`.
    pub bearer_token: Option<String>,
    /// Postgres schema (`Accept-Profile` / `Content-Profile`); `None` uses the default (`public`).
    pub schema: Option<String>,
    /// Per-request timeout (transport default when `None`).
    pub timeout: Option<Duration>,
    /// Rows per upsert request.
    pub batch_size: usize,
    /// Manage collections through the `nexura_ensure_collection` / `nexura_drop_collection` RPC
    /// functions from [`admin_sql`](crate::admin_sql) (needs the service role key). When `false`,
    /// `ensure_collection` only verifies that the table installed by `setup_sql` exists.
    pub admin_rpc: bool,
}

impl fmt::Debug for SupabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupabaseConfig")
            .field("url", &self.url)
            .field("api_key", &"***")
            .field("bearer_token", &self.bearer_token.as_ref().map(|_| "***"))
            .field("schema", &self.schema)
            .field("timeout", &self.timeout)
            .field("batch_size", &self.batch_size)
            .field("admin_rpc", &self.admin_rpc)
            .finish()
    }
}

impl SupabaseConfig {
    /// Config for project `url` and `api_key` (trailing slashes trimmed), 200-row batches.
    pub fn new(url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            url: url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            bearer_token: None,
            schema: None,
            timeout: None,
            batch_size: 200,
            admin_rpc: false,
        }
    }

    /// Send this token (for example a signed-in user's JWT) as `Authorization: Bearer`.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Use another exposed Postgres schema.
    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = Some(schema.into());
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    /// Rows per upsert request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Enable or disable managing collections through the admin RPC functions.
    pub fn with_admin_rpc(mut self, on: bool) -> Self {
        self.admin_rpc = on;
        self
    }

    /// Read `SUPABASE_URL` and `SUPABASE_SERVICE_ROLE_KEY` (falling back to `SUPABASE_KEY`).
    /// Missing values stay empty and fail at the first request with an authentication error.
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Self::new(
            get("SUPABASE_URL").unwrap_or_default(),
            get("SUPABASE_SERVICE_ROLE_KEY").or_else(|| get("SUPABASE_KEY")).unwrap_or_default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_masking() {
        let c = SupabaseConfig::from_env_with(|k| match k {
            "SUPABASE_URL" => Some("https://abc.supabase.co/".into()),
            "SUPABASE_KEY" => Some("sb_secret_sekrit".into()),
            _ => None,
        });
        assert_eq!(c.url, "https://abc.supabase.co");
        assert_eq!(c.api_key, "sb_secret_sekrit");
        let c = c.with_bearer_token("jwt-secret");
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("sekrit") && !dbg.contains("jwt-secret"), "{dbg}");

        let pref = SupabaseConfig::from_env_with(|k| match k {
            "SUPABASE_SERVICE_ROLE_KEY" => Some("srv".into()),
            "SUPABASE_KEY" => Some("other".into()),
            _ => None,
        });
        assert_eq!(pref.api_key, "srv");
        assert_eq!(SupabaseConfig::new("u", "k").with_batch_size(0).batch_size, 1);
        assert!(!SupabaseConfig::new("u", "k").admin_rpc);
    }
}
