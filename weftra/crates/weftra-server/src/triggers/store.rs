//! Trigger persistence: the `trigger` rows and the `trigger_event` ledger (spec 10 2.14), with the
//! SQLite implementation.
//!
//! Reads of an owned trigger filter on `user_id` in SQL, so a foreign id behaves like a missing one.
//! The global lookups (`get_trigger_global`, `find_trigger_by_public_id`, the dispatcher's scans) are
//! used only by the ingress route and the background loop.

use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::Row;

use crate::sqlite::{backend, json_text, parse_json, SqliteStore};
use crate::store::StoreResult;

/// Trigger lifecycle states.
pub mod state {
    /// Reconciled from the canvas (or created) but not armed.
    pub const PENDING: &str = "pending";
    /// Armed: the scheduler and the ingress route produce events.
    pub const ACTIVE: &str = "active";
    /// Taken out of service by the owner (or its node left the canvas).
    pub const PAUSED: &str = "paused";
    /// Expired (vendor triggers; kept for the vocabulary).
    pub const EXPIRED: &str = "expired";
    /// Needs a reconnect (vendor triggers; kept for the vocabulary).
    pub const NEEDS_RECONNECT: &str = "needs_reconnect";
    /// Its configuration stopped validating while armed.
    pub const ERROR: &str = "error";
    /// Terminal.
    pub const DEAD: &str = "dead";
}

/// Ledger row states.
pub mod event_state {
    /// Waiting for a dispatcher (`available_at` reached).
    pub const PENDING: &str = "pending";
    /// Leased by a dispatcher.
    pub const CLAIMED: &str = "claimed";
    /// A background job exists for the row.
    pub const DISPATCHED: &str = "dispatched";
    /// The job completed.
    pub const COMPLETED: &str = "completed";
    /// The job failed, or the trigger could not run it (terminal, no retry).
    pub const FAILED: &str = "failed";
    /// Dead-lettered after `max_attempts` attempts to start a job.
    pub const DEAD: &str = "dead";
}

/// One trigger on one flow, owned by the flow owner.
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerRow {
    /// UUID.
    pub id: String,
    /// Flow it fires.
    pub flow_id: String,
    /// Owner (runs execute as this user).
    pub user_id: String,
    /// Display name.
    pub name: String,
    /// `schedule`, `inbound_webhook` (or any lowercase dotted kind created through the API).
    pub kind: String,
    /// Provider id (`None` for the core triggers).
    pub provider: Option<String>,
    /// Canvas node the trigger was reconciled from (`None` for API-created triggers).
    pub node_id: Option<String>,
    /// Kind-specific configuration (`cron`, `timezone`, `catchup_policy`, `share_session`, `payload_schema`).
    pub config: Value,
    /// See [`state`].
    pub state: String,
    /// `per_event` or `shared`.
    pub session_policy: String,
    /// Events of this trigger in flight at once (1..=100).
    pub concurrency_limit: i64,
    /// Attempts to start a job before an event is dead-lettered (1..=20).
    pub max_attempts: i64,
    /// Opaque ingress address (minted with the signing secret).
    pub public_id: Option<String>,
    /// Signing secret, encrypted with the server key.
    pub signing_secret_encrypted: Option<String>,
    /// Next scheduled fire (RFC 3339, UTC).
    pub next_fire_at: Option<String>,
    /// Last dispatch.
    pub last_fired_at: Option<String>,
    /// Why the trigger is not serving, or the last schedule problem.
    pub last_error: Option<String>,
    /// Pinned flow version (Langflow `flow_version_id`).
    pub pinned_version_id: Option<String>,
    /// Creation time.
    pub created_at: String,
    /// Last change.
    pub updated_at: String,
}

impl TriggerRow {
    /// Langflow's `TriggerRead`.
    pub fn to_read(&self) -> Value {
        json!({
            "id": self.id, "flow_id": self.flow_id, "user_id": self.user_id, "name": self.name, "kind": self.kind,
            "provider": self.provider, "node_id": self.node_id, "connection_id": null, "config": self.config,
            "state": self.state, "binding_target": "flow", "deployment_id": null, "flow_version_id": self.pinned_version_id,
            "session_policy": self.session_policy, "concurrency_limit": self.concurrency_limit, "max_attempts": self.max_attempts,
            "next_fire_at": self.next_fire_at, "last_fired_at": self.last_fired_at, "last_error": self.last_error,
            "created_at": self.created_at, "updated_at": self.updated_at,
        })
    }
}

/// One fired occurrence of a trigger: the unit the dispatcher leases.
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerEventRow {
    /// UUID.
    pub id: String,
    /// Trigger.
    pub trigger_id: String,
    /// Unique per trigger: the database collapses duplicates.
    pub dedupe_key: String,
    /// See [`event_state`].
    pub state: String,
    /// Job start attempts spent.
    pub attempt: i64,
    /// Not claimable before this time.
    pub available_at: String,
    /// Dispatcher holding the lease.
    pub lease_owner: Option<String>,
    /// Lease expiry.
    pub lease_expires_at: Option<String>,
    /// The event (schedule tick, ingress delivery, test payload).
    pub payload: Value,
    /// Session the run used.
    pub session_id: Option<String>,
    /// Background job.
    pub job_id: Option<String>,
    /// Original event of a replay.
    pub replay_of_event_id: Option<String>,
    /// Failure reason.
    pub error: Option<String>,
    /// Creation time.
    pub created_at: String,
    /// Last change.
    pub updated_at: String,
}

impl TriggerEventRow {
    /// A new pending event.
    pub fn new(trigger_id: &str, dedupe_key: &str, payload: Value, now: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            trigger_id: trigger_id.to_owned(),
            dedupe_key: dedupe_key.to_owned(),
            state: event_state::PENDING.into(),
            attempt: 0,
            available_at: now.to_owned(),
            lease_owner: None,
            lease_expires_at: None,
            payload,
            session_id: None,
            job_id: None,
            replay_of_event_id: None,
            error: None,
            created_at: now.to_owned(),
            updated_at: now.to_owned(),
        }
    }

    /// Langflow's `TriggerEventRead`.
    pub fn to_read(&self) -> Value {
        json!({
            "id": self.id, "trigger_id": self.trigger_id, "dedupe_key": self.dedupe_key, "state": self.state, "attempt": self.attempt,
            "available_at": self.available_at, "payload": self.payload, "session_id": self.session_id, "job_id": self.job_id,
            "replay_of_event_id": self.replay_of_event_id, "error": self.error, "created_at": self.created_at, "updated_at": self.updated_at,
        })
    }
}

/// Persistence of triggers and their event ledger (reached through `FlowStore::triggers`).
#[async_trait]
pub trait TriggerStore: Send + Sync {
    /// Insert a trigger (`(flow_id, node_id)` and `public_id` are unique: conflict).
    async fn create_trigger(&self, t: &TriggerRow) -> StoreResult<()>;
    /// A trigger of the owner.
    async fn get_trigger(&self, user_id: &str, id: &str) -> StoreResult<Option<TriggerRow>>;
    /// A trigger by id, any owner (background loop).
    async fn get_trigger_global(&self, id: &str) -> StoreResult<Option<TriggerRow>>;
    /// The owner's triggers of a flow, newest first.
    async fn list_triggers(&self, user_id: &str, flow_id: &str, limit: i64, offset: i64) -> StoreResult<Vec<TriggerRow>>;
    /// Every trigger of a flow reconciled from a canvas node.
    async fn list_node_triggers(&self, flow_id: &str) -> StoreResult<Vec<TriggerRow>>;
    /// Every trigger in `state` of `kind`.
    async fn list_triggers_in_state(&self, kind: &str, state: &str) -> StoreResult<Vec<TriggerRow>>;
    /// The trigger behind an ingress address.
    async fn find_trigger_by_public_id(&self, public_id: &str) -> StoreResult<Option<TriggerRow>>;
    /// Replace the mutable columns of a trigger (matched by id). False when missing.
    async fn update_trigger(&self, t: &TriggerRow) -> StoreResult<bool>;
    /// Delete a trigger of the owner and its ledger. False when missing.
    async fn delete_trigger(&self, user_id: &str, id: &str) -> StoreResult<bool>;

    /// Append a ledger row unless `(trigger_id, dedupe_key)` exists. Returns the stored row and whether
    /// it was created.
    async fn append_trigger_event(&self, e: &TriggerEventRow) -> StoreResult<(TriggerEventRow, bool)>;
    /// One ledger row of a trigger.
    async fn get_trigger_event(&self, trigger_id: &str, id: &str) -> StoreResult<Option<TriggerEventRow>>;
    /// Ledger rows of a trigger, newest first.
    async fn list_trigger_events(&self, trigger_id: &str, limit: i64, offset: i64) -> StoreResult<Vec<TriggerEventRow>>;
    /// Replace the mutable columns of a ledger row when it is still in `expect_state` held by
    /// `expect_lease_owner` (`None`: any holder). False when the guard failed.
    async fn update_trigger_event(&self, e: &TriggerEventRow, expect_state: &str, expect_lease_owner: Option<&str>) -> StoreResult<bool>;
    /// Lease up to `limit` due pending rows to `owner` until `lease_until`, respecting each trigger's
    /// `concurrency_limit` (claimed + dispatched rows count as in flight). Triggers are visited
    /// longest-waiting first and each contributes at most its headroom.
    async fn claim_trigger_events(&self, owner: &str, now: &str, lease_until: &str, limit: i64) -> StoreResult<Vec<TriggerEventRow>>;
    /// Rows in `state` (with `lease_expires_at < before` when given), oldest first.
    async fn list_trigger_events_in_state(&self, state: &str, lease_expired_before: Option<&str>, limit: i64) -> StoreResult<Vec<TriggerEventRow>>;
    /// Delete terminal rows created before the cutoff. Returns how many.
    async fn purge_trigger_events(&self, created_before: &str) -> StoreResult<u64>;
}

fn trigger_from(r: &SqliteRow) -> TriggerRow {
    TriggerRow {
        id: r.get("id"),
        flow_id: r.get("flow_id"),
        user_id: r.get("user_id"),
        name: r.get("name"),
        kind: r.get("kind"),
        provider: r.get("provider"),
        node_id: r.get("node_id"),
        config: parse_json(r.get("config")).unwrap_or_else(|| json!({})),
        state: r.get("state"),
        session_policy: r.get("session_policy"),
        concurrency_limit: r.get("concurrency_limit"),
        max_attempts: r.get("max_attempts"),
        public_id: r.get("public_id"),
        signing_secret_encrypted: r.get("signing_secret_encrypted"),
        next_fire_at: r.get("next_fire_at"),
        last_fired_at: r.get("last_fired_at"),
        last_error: r.get("last_error"),
        pinned_version_id: r.get("pinned_version_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn event_from(r: &SqliteRow) -> TriggerEventRow {
    TriggerEventRow {
        id: r.get("id"),
        trigger_id: r.get("trigger_id"),
        dedupe_key: r.get("dedupe_key"),
        state: r.get("state"),
        attempt: r.get("attempt"),
        available_at: r.get("available_at"),
        lease_owner: r.get("lease_owner"),
        lease_expires_at: r.get("lease_expires_at"),
        payload: parse_json(r.get("payload")).unwrap_or_else(|| json!({})),
        session_id: r.get("session_id"),
        job_id: r.get("job_id"),
        replay_of_event_id: r.get("replay_of_event_id"),
        error: r.get("error"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

// Every write goes through the store's single writer connection (`writer_pool`), reads through the
// reader pool; the claim transaction runs every statement on its own `tx`.

/// The trigger migration's statements (appended to `MIGRATIONS` in `sqlite.rs`). `trigger` is an SQL
/// keyword, hence the quotes. The SQLite triggers keep the ledger consistent with every existing flow,
/// folder and user deletion path without touching them.
pub(crate) const MIGRATION: &[&str] = &[
    "CREATE TABLE \"trigger\" (id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, user_id TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, provider TEXT, node_id TEXT, config TEXT NOT NULL DEFAULT '{}', state TEXT NOT NULL DEFAULT 'pending', session_policy TEXT NOT NULL DEFAULT 'per_event', concurrency_limit INTEGER NOT NULL DEFAULT 1, max_attempts INTEGER NOT NULL DEFAULT 5, public_id TEXT, signing_secret_encrypted TEXT, next_fire_at TEXT, last_fired_at TEXT, last_error TEXT, pinned_version_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
    "CREATE UNIQUE INDEX trigger_flow_node_uq ON \"trigger\"(flow_id, node_id) WHERE node_id IS NOT NULL",
    "CREATE UNIQUE INDEX trigger_public_id_uq ON \"trigger\"(public_id) WHERE public_id IS NOT NULL",
    "CREATE INDEX trigger_state_ix ON \"trigger\"(state, kind)",
    "CREATE INDEX trigger_user_flow_ix ON \"trigger\"(user_id, flow_id)",
    "CREATE TABLE trigger_event (id TEXT PRIMARY KEY, trigger_id TEXT NOT NULL, dedupe_key TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'pending', attempt INTEGER NOT NULL DEFAULT 0, available_at TEXT NOT NULL, lease_owner TEXT, lease_expires_at TEXT, payload TEXT NOT NULL DEFAULT '{}', session_id TEXT, job_id TEXT, replay_of_event_id TEXT, error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE(trigger_id, dedupe_key))",
    "CREATE INDEX trigger_event_due_ix ON trigger_event(state, available_at)",
    "CREATE INDEX trigger_event_trigger_ix ON trigger_event(trigger_id, created_at)",
    "CREATE TRIGGER trigger_cascade_flow AFTER DELETE ON flow BEGIN DELETE FROM \"trigger\" WHERE flow_id = OLD.id; END",
    "CREATE TRIGGER trigger_cascade_events AFTER DELETE ON \"trigger\" BEGIN DELETE FROM trigger_event WHERE trigger_id = OLD.id; END",
];

const IN_FLIGHT: &str = "('claimed', 'dispatched')";

#[async_trait]
impl TriggerStore for SqliteStore {
    async fn create_trigger(&self, t: &TriggerRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO \"trigger\" (id, flow_id, user_id, name, kind, provider, node_id, config, state, session_policy, concurrency_limit, max_attempts, public_id, signing_secret_encrypted, next_fire_at, last_fired_at, last_error, pinned_version_id, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&t.id)
            .bind(&t.flow_id)
            .bind(&t.user_id)
            .bind(&t.name)
            .bind(&t.kind)
            .bind(&t.provider)
            .bind(&t.node_id)
            .bind(json_text(&t.config))
            .bind(&t.state)
            .bind(&t.session_policy)
            .bind(t.concurrency_limit)
            .bind(t.max_attempts)
            .bind(&t.public_id)
            .bind(&t.signing_secret_encrypted)
            .bind(&t.next_fire_at)
            .bind(&t.last_fired_at)
            .bind(&t.last_error)
            .bind(&t.pinned_version_id)
            .bind(&t.created_at)
            .bind(&t.updated_at)
            .execute(self.writer_pool())
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn get_trigger(&self, user_id: &str, id: &str) -> StoreResult<Option<TriggerRow>> {
        let row = sqlx::query("SELECT * FROM \"trigger\" WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(self.pool()).await.map_err(backend)?;
        Ok(row.as_ref().map(trigger_from))
    }

    async fn get_trigger_global(&self, id: &str) -> StoreResult<Option<TriggerRow>> {
        let row = sqlx::query("SELECT * FROM \"trigger\" WHERE id = ?").bind(id).fetch_optional(self.pool()).await.map_err(backend)?;
        Ok(row.as_ref().map(trigger_from))
    }

    async fn list_triggers(&self, user_id: &str, flow_id: &str, limit: i64, offset: i64) -> StoreResult<Vec<TriggerRow>> {
        let rows = sqlx::query("SELECT * FROM \"trigger\" WHERE user_id = ? AND flow_id = ? ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?")
            .bind(user_id)
            .bind(flow_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(backend)?;
        Ok(rows.iter().map(trigger_from).collect())
    }

    async fn list_node_triggers(&self, flow_id: &str) -> StoreResult<Vec<TriggerRow>> {
        let rows = sqlx::query("SELECT * FROM \"trigger\" WHERE flow_id = ? AND node_id IS NOT NULL").bind(flow_id).fetch_all(self.pool()).await.map_err(backend)?;
        Ok(rows.iter().map(trigger_from).collect())
    }

    async fn list_triggers_in_state(&self, kind: &str, state: &str) -> StoreResult<Vec<TriggerRow>> {
        let rows = sqlx::query("SELECT * FROM \"trigger\" WHERE kind = ? AND state = ? ORDER BY created_at").bind(kind).bind(state).fetch_all(self.pool()).await.map_err(backend)?;
        Ok(rows.iter().map(trigger_from).collect())
    }

    async fn find_trigger_by_public_id(&self, public_id: &str) -> StoreResult<Option<TriggerRow>> {
        let row = sqlx::query("SELECT * FROM \"trigger\" WHERE public_id = ?").bind(public_id).fetch_optional(self.pool()).await.map_err(backend)?;
        Ok(row.as_ref().map(trigger_from))
    }

    async fn update_trigger(&self, t: &TriggerRow) -> StoreResult<bool> {
        let n = sqlx::query("UPDATE \"trigger\" SET name=?, kind=?, provider=?, node_id=?, config=?, state=?, session_policy=?, concurrency_limit=?, max_attempts=?, public_id=?, signing_secret_encrypted=?, next_fire_at=?, last_fired_at=?, last_error=?, pinned_version_id=?, updated_at=? WHERE id=?")
            .bind(&t.name)
            .bind(&t.kind)
            .bind(&t.provider)
            .bind(&t.node_id)
            .bind(json_text(&t.config))
            .bind(&t.state)
            .bind(&t.session_policy)
            .bind(t.concurrency_limit)
            .bind(t.max_attempts)
            .bind(&t.public_id)
            .bind(&t.signing_secret_encrypted)
            .bind(&t.next_fire_at)
            .bind(&t.last_fired_at)
            .bind(&t.last_error)
            .bind(&t.pinned_version_id)
            .bind(&t.updated_at)
            .bind(&t.id)
            .execute(self.writer_pool())
            .await
            .map_err(backend)?
            .rows_affected();
        Ok(n > 0)
    }

    async fn delete_trigger(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        // the `trigger_cascade_events` SQLite trigger removes the ledger
        let n = sqlx::query("DELETE FROM \"trigger\" WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(self.writer_pool()).await.map_err(backend)?.rows_affected();
        Ok(n > 0)
    }

    async fn append_trigger_event(&self, e: &TriggerEventRow) -> StoreResult<(TriggerEventRow, bool)> {
        let n = sqlx::query("INSERT INTO trigger_event (id, trigger_id, dedupe_key, state, attempt, available_at, lease_owner, lease_expires_at, payload, session_id, job_id, replay_of_event_id, error, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(trigger_id, dedupe_key) DO NOTHING")
            .bind(&e.id)
            .bind(&e.trigger_id)
            .bind(&e.dedupe_key)
            .bind(&e.state)
            .bind(e.attempt)
            .bind(&e.available_at)
            .bind(&e.lease_owner)
            .bind(&e.lease_expires_at)
            .bind(json_text(&e.payload))
            .bind(&e.session_id)
            .bind(&e.job_id)
            .bind(&e.replay_of_event_id)
            .bind(&e.error)
            .bind(&e.created_at)
            .bind(&e.updated_at)
            .execute(self.writer_pool())
            .await
            .map_err(backend)?
            .rows_affected();
        let row = sqlx::query("SELECT * FROM trigger_event WHERE trigger_id = ? AND dedupe_key = ?").bind(&e.trigger_id).bind(&e.dedupe_key).fetch_one(self.writer_pool()).await.map_err(backend)?;
        Ok((event_from(&row), n > 0))
    }

    async fn get_trigger_event(&self, trigger_id: &str, id: &str) -> StoreResult<Option<TriggerEventRow>> {
        let row = sqlx::query("SELECT * FROM trigger_event WHERE id = ? AND trigger_id = ?").bind(id).bind(trigger_id).fetch_optional(self.pool()).await.map_err(backend)?;
        Ok(row.as_ref().map(event_from))
    }

    async fn list_trigger_events(&self, trigger_id: &str, limit: i64, offset: i64) -> StoreResult<Vec<TriggerEventRow>> {
        let rows = sqlx::query("SELECT * FROM trigger_event WHERE trigger_id = ? ORDER BY created_at DESC, rowid DESC LIMIT ? OFFSET ?")
            .bind(trigger_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(backend)?;
        Ok(rows.iter().map(event_from).collect())
    }

    async fn update_trigger_event(&self, e: &TriggerEventRow, expect_state: &str, expect_lease_owner: Option<&str>) -> StoreResult<bool> {
        let n = sqlx::query("UPDATE trigger_event SET state=?, attempt=?, available_at=?, lease_owner=?, lease_expires_at=?, payload=?, session_id=?, job_id=?, error=?, updated_at=? WHERE id=? AND state=? AND (? IS NULL OR lease_owner = ?)")
            .bind(&e.state)
            .bind(e.attempt)
            .bind(&e.available_at)
            .bind(&e.lease_owner)
            .bind(&e.lease_expires_at)
            .bind(json_text(&e.payload))
            .bind(&e.session_id)
            .bind(&e.job_id)
            .bind(&e.error)
            .bind(&e.updated_at)
            .bind(&e.id)
            .bind(expect_state)
            .bind(expect_lease_owner)
            .bind(expect_lease_owner)
            .execute(self.writer_pool())
            .await
            .map_err(backend)?
            .rows_affected();
        Ok(n > 0)
    }

    async fn claim_trigger_events(&self, owner: &str, now: &str, lease_until: &str, limit: i64) -> StoreResult<Vec<TriggerEventRow>> {
        // one write transaction: the capacity check and the claims cannot interleave with another claimant
        let mut tx = self.writer_pool().begin().await.map_err(backend)?;
        let due = format!(
            "SELECT e.trigger_id AS trigger_id, t.concurrency_limit - (SELECT COUNT(*) FROM trigger_event f WHERE f.trigger_id = e.trigger_id AND f.state IN {IN_FLIGHT}) AS headroom \
             FROM trigger_event e JOIN \"trigger\" t ON t.id = e.trigger_id \
             WHERE e.state = 'pending' AND e.available_at <= ? GROUP BY e.trigger_id HAVING headroom > 0 ORDER BY MIN(e.available_at) LIMIT ?"
        );
        let triggers: Vec<(String, i64)> = sqlx::query(&due)
            .bind(now)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(backend)?
            .iter()
            .map(|r| (r.get::<String, _>("trigger_id"), r.get::<i64, _>("headroom")))
            .collect();
        let mut claimed = vec![];
        for (trigger_id, headroom) in triggers {
            let take = headroom.min(limit - claimed.len() as i64);
            if take <= 0 {
                break;
            }
            let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM trigger_event WHERE trigger_id = ? AND state = 'pending' AND available_at <= ? ORDER BY available_at, created_at, rowid LIMIT ?")
                .bind(&trigger_id)
                .bind(now)
                .bind(take)
                .fetch_all(&mut *tx)
                .await
                .map_err(backend)?;
            for id in ids {
                let n = sqlx::query("UPDATE trigger_event SET state = 'claimed', lease_owner = ?, lease_expires_at = ?, updated_at = ? WHERE id = ? AND state = 'pending'")
                    .bind(owner)
                    .bind(lease_until)
                    .bind(now)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .map_err(backend)?
                    .rows_affected();
                if n == 1 {
                    let row = sqlx::query("SELECT * FROM trigger_event WHERE id = ?").bind(&id).fetch_one(&mut *tx).await.map_err(backend)?;
                    claimed.push(event_from(&row));
                }
            }
        }
        tx.commit().await.map_err(backend)?;
        Ok(claimed)
    }

    async fn list_trigger_events_in_state(&self, state: &str, lease_expired_before: Option<&str>, limit: i64) -> StoreResult<Vec<TriggerEventRow>> {
        let rows = sqlx::query("SELECT * FROM trigger_event WHERE state = ? AND (? IS NULL OR lease_expires_at < ?) ORDER BY available_at, rowid LIMIT ?")
            .bind(state)
            .bind(lease_expired_before)
            .bind(lease_expired_before)
            .bind(limit)
            .fetch_all(self.pool())
            .await
            .map_err(backend)?;
        Ok(rows.iter().map(event_from).collect())
    }

    async fn purge_trigger_events(&self, created_before: &str) -> StoreResult<u64> {
        let n = sqlx::query("DELETE FROM trigger_event WHERE state IN ('completed', 'failed', 'dead') AND created_at < ?").bind(created_before).execute(self.writer_pool()).await.map_err(backend)?.rows_affected();
        Ok(n)
    }
}
