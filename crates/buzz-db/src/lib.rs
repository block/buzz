#![deny(unsafe_code)]
#![warn(missing_docs)]
//! buzz-db — Postgres event store for Buzz.
//!
//! ## Design invariants
//! - AUTH events (kind 22242) are never stored — they carry bearer tokens.
//! - Ephemeral events (20000–29999) are never stored — Redis pub/sub only.
//! - Events table is partitioned by month on `created_at`.
//! - No FK references to partitioned tables.
//! - Uses `sqlx::query()` (runtime) not `sqlx::query!()` (compile-time).
//!
//! ## Runtime and store ownership
//! Database runtime infrastructure and domain persistence are physically
//! separated behind this crate-root compatibility facade:
//!
//! - Runtime concerns own pool construction, writer/replica routing,
//!   transactions, sessions, metrics, health support, and migrations.
//! - Store concerns own domain-specific SQL, row mapping, locking, mutation
//!   rules, indexes, and focused persistence tests.
//!
//! Existing crate-root modules, records, and [`Db`] methods remain the public
//! API. The internal `runtime` and `store` namespaces are not public APIs.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

// scope-lint: manual: mention delete binds community_id = $1; every caller retire SQL does too
/// Wrap `$retire`, an `UPDATE`/`DELETE` on `events` that retires a
/// coordinate's previous head, so the same statement drops those rows' mention
/// index entries. Mention-index reads (`#p` filters and feeds) never return a
/// retired row, so its mention rows are dead weight they must walk and
/// discard: one per member for every kind:39002 roster republish. `$1` must
/// bind the community.
///
/// The addressable path, the relay's member snapshot, and the kind:13534
/// list writer (whose `member` tags index no mentions) supersede through
/// this, so a head and its mention rows leave together when a newer head
/// replaces it. NIP-33 parameterized replacement drops its superseded rows'
/// mentions itself (`remove_coordinate_versions_in_tx`). Channel deletion
/// (`soft_delete_discovery_events`) retires live heads without a
/// replacement and does not go through this.
macro_rules! superseded_with_mentions_sql {
    ($retire:expr) => {
        concat!(
            "WITH superseded AS (",
            $retire,
            " RETURNING id) \
             DELETE FROM event_mentions mention USING superseded \
             WHERE mention.community_id = $1 AND mention.event_id = superseded.id"
        )
    };
}

/// The predicate a read-access query puts on a `channel_members` row aliased
/// `$alias`: the row is active and its role may read. A `writer` may post but
/// not read, so it is an active row that read access must skip. Spell the
/// predicate only here (docs/database.md section 9); a statement that means
/// every member, writers included, is a roster and carries
/// `// scope-lint: roster:` instead. The text stays `role::text <> 'writer'`
/// so a database without the `writer` enum value still runs it. Static SQL
/// joins it in `concat!`, which `buzz-scope-lint` expands to check the
/// membership rule; dynamic SQL joins it the same way.
macro_rules! readable_member {
    ($alias:literal) => {
        concat!(
            $alias,
            ".removed_at IS NULL AND ",
            $alias,
            ".role::text <> 'writer'"
        )
    };
}

// `#[datastore_span]` names `::buzz_db::datastore_span`, including inside this crate.
extern crate self as buzz_db;

mod runtime;
mod store;

/// Concurrency caps whose limit can change at runtime.
pub mod concurrency_gate;

/// Database error types.
pub mod error;

#[doc(hidden)]
pub mod datastore_span;

#[cfg(test)]
mod test_support;

pub use runtime::{
    migration, replica_fence, ColdStartError, CommunityTx, Db, DbConfig, DbConnectionOutcome,
    DbConnectionStep, DbPoolRole, DbPoolStats, DbReadinessOutcome, ReadSession, Scope,
    SessionIdentity, WriteScope, HOME_CHANNEL_ID,
};

/// Valid low-cardinality `(pool_role, operation)` pairs for pool-acquisition telemetry.
pub const DB_POOL_ACQUIRE_VALID_PAIRS: [(&str, &str); 11] =
    runtime::observability::POOL_ACQUIRE_VALID_PAIRS;

/// Raw Prometheus series ceiling per relay pod for the operation-aware contract.
pub const DB_POOL_ACQUIRE_RAW_SERIES_PER_POD: usize =
    runtime::observability::POOL_ACQUIRE_RAW_SERIES_PER_POD;

/// Valid database connection role/step pairs with a start counter.
pub const DB_CONNECTION_STARTED_STEPS: [(DbPoolRole, DbConnectionStep); 3] =
    runtime::CONNECTION_STARTED_STEPS;

/// Valid database connection role/step pairs with a duration histogram.
pub const DB_CONNECTION_DURATION_STEPS: [(DbPoolRole, DbConnectionStep); 3] =
    runtime::CONNECTION_DURATION_STEPS;

/// Valid database connection role/step/outcome terminal combinations.
pub const DB_CONNECTION_TERMINALS: [(DbPoolRole, DbConnectionStep, DbConnectionOutcome); 12] =
    runtime::CONNECTION_TERMINALS;

/// Raw Prometheus series ceiling per pod for connection-step telemetry.
pub const DB_CONNECTION_RAW_SERIES_PER_POD: usize = runtime::CONNECTION_RAW_SERIES_PER_POD;
pub(crate) use runtime::{
    begin_community_event_write_transaction,
    begin_community_event_write_transaction_with_legacy_metrics, begin_community_sweep_transaction,
    begin_community_write_transaction, insert_mentions_in_transaction, observability, route_proof,
    sweep_admitted_communities, ReadSessionInner, RouteDecision, RoutePredicate,
};
pub use store::{
    admin_moderation, allowlist, api_token, archived_identities, artifact, artifact_sync,
    audit_log, channel, channel_members, community, community_auth, deletion, dm, entity_deletion,
    event, feed, git_repo, group_discovery, leader_lock, media, membership_snapshot, moderation,
    nip_fi_binding, operator_listener, partition, personal_read, pins, product_feedback, push,
    reaction, read_state, relay_admin_actions, relay_invite, relay_members, relay_operators,
    reminder, replaceable, search, search_backfill, search_index, search_outbox,
    storage_accounting, thread, thread_window, user, user_deletion, user_deletion_fences, workflow,
};

pub use allowlist::AllowlistEntry;
pub use api_token::{ApiTokenRecord, TokenSummary};
pub use audit_log::{AuditAppendError, AuditLog, AuditLogHead, AuditLogRow};
pub use community::{
    ArchivedCommunityRecord, CommunityRecord, CreateCommunityWithOwnerResult,
    CreatedCommunityRecord, EnsuredCommunityRecord, OwnedCommunityRecord, UnarchiveCommunityResult,
    UnarchivedCommunityRecord,
};
pub use concurrency_gate::{ConcurrencyGate, GatePermit};
pub use error::{DbError, Result};
pub use event::{ChannelHeadPrecondition, ChannelHeadWriteStatus, DeletionTarget};
pub use event::{EventQuery, DEFAULT_MAX_PAGE_LIMIT};
pub use leader_lock::SessionLeader;
pub use nip_fi_binding::{NipFiBindingRecord, NipFiUnbind, RowCapExceeded};
pub use reaction::ReactionEventInsertOutcome;
pub use reminder::DueReminder;
pub use search::SearchStore;
pub use store::{ArtifactSnapshot, SnapshotDenied};

/// A value read from the database, with when its reading connection was
/// checked out of the pool.
///
/// The statement that produced `value` started after `read_at`, so its
/// snapshot is no older than `read_at`. A cache that serves `value` for a
/// bound after `read_at` is never staler than that bound, however long the
/// read waited for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadAt<T> {
    /// The value as read.
    pub value: T,
    /// When the connection that read `value` was checked out.
    pub read_at: std::time::Instant,
}

use buzz_core::CommunityId;

/// Durable NIP-FI verified-profile projection state.
pub use store::verified_profiles;
