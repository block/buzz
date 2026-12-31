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
/// index entries. The statement returns each deleted mention row as
/// `(event_id, event_created_at, channel_id, pubkey_hex)`, which the caller
/// passes to `user_mentions::removed_from_rows` and queues. Mention-index reads (`#p` filters and feeds) never return a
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
        superseded_with_mentions_sql!(@rows $retire, "")
    };
    (hard, $retire:expr) => {
        // Return each removed event key even if there were no mentions.
        superseded_with_mentions_sql!(@rows $retire, " UNION ALL SELECT id, created_at, NULL::uuid, NULL::text FROM superseded")
    };
    (@rows $retire:expr, $extra:literal) => {
        concat!(
            "WITH superseded AS (",
            $retire,
            " RETURNING id, created_at, channel_id), ",
            "gone AS (DELETE FROM event_mentions mention USING superseded \
             WHERE mention.community_id = $1 AND mention.event_id = superseded.id \
             RETURNING mention.event_id, mention.event_created_at, mention.channel_id, \
             mention.pubkey_hex) \
             SELECT event_id, event_created_at, channel_id, pubkey_hex FROM gone",
            $extra
        )
    };
}

/// When the current membership of the `channel_members` row aliased `$alias`
/// began, as a SQL expression: the moment of its latest rejoin
/// (`member_since`), or its first join (`joined_at`) for a row that never
/// rejoined, or rejoined before `member_since` existed. A group mention
/// counts for a reader only if the relay received it at or after this. Every
/// read of that rule goes through here, so the start is defined once.
/// `joined_at` defaults to `clock_timestamp()`, the moment the row is written,
/// so a first join made while waiting on the membership lock is dated after a
/// message that arrived during the wait.
///
/// The writing side is the `member_since = CASE WHEN channel_members.removed_at
/// IS NOT NULL THEN clock_timestamp() ELSE channel_members.member_since END`
/// assignment in the `DO UPDATE SET` of every `channel_members` upsert that
/// clears `removed_at`. It is spelled out in each, not built by a macro: the
/// event-floor source scanner (`tests/observability_source.rs`) reads an
/// opaque `concat!` argument in a `SET` list as a possible floor column.
macro_rules! member_start_sql {
    ($alias:literal) => {
        concat!(
            "COALESCE(",
            $alias,
            ".member_since, ",
            $alias,
            ".joined_at)"
        )
    };
}

/// Whether a person was a member of any of some groups at an instant, as a
/// SQL expression: `$community`, `$groups` (a `uuid[]`), `$person` and `$at`
/// are SQL for each. One primary-key probe per group. A named channel counts
/// only if it is a group: a relay with the switch off stores any channel id in
/// a `g` tag, and membership in a stream must not stand in for the one a
/// reader lost. A deleted group no longer counts. Membership alone decides
/// otherwise, whether or not the group is mentionable now. Push delivery and
/// the preview lookup both read this rule here.
macro_rules! member_of_any_at_sql {
    ($community:literal, $groups:literal, $person:literal, $at:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM channel_members gm \
             JOIN channels gc ON gc.community_id = gm.community_id AND gc.id = gm.channel_id \
             WHERE gm.community_id = ",
            $community,
            " AND gm.channel_id = ANY(",
            $groups,
            ") AND gm.pubkey = ",
            $person,
            " AND gm.role <> 'writer' AND gc.channel_type = 'group' \
             AND gc.deleted_at IS NULL AND ",
            member_start_sql!("gm"),
            " <= ",
            $at,
            " AND (gm.removed_at IS NULL OR gm.removed_at > ",
            $at,
            "))"
        )
    };
}

extern crate self as buzz_db;

mod runtime;
mod store;
pub use runtime::request_deadline::{
    current_request_deadline, has_request_deadline, with_request_deadline,
};

pub use store::event_follow_up::set_media_reference_writer_enabled;

/// Concurrency caps whose limit can change at runtime.
pub mod concurrency_gate;

/// Database error types.
pub mod error;

#[doc(hidden)]
pub mod datastore_span;

#[cfg(test)]
mod test_support;

pub use runtime::{
    channel_from_db, migration, replica_fence, ColdStartError, CommunityTx, ControlPlane, Db,
    DbConfig, DbConnectionOutcome, DbConnectionStep, DbPoolRole, DbPoolStats, DbReadinessOutcome,
    ReadSession, Scope, SessionIdentity, WriteScope, HOME_CHANNEL_ID,
};
pub(crate) use runtime::{channel_less_sql, channel_to_db};

/// Valid low-cardinality `(pool_role, operation)` pairs for pool-acquisition telemetry.
pub const DB_POOL_ACQUIRE_VALID_PAIRS: [(&str, &str); 12] =
    runtime::observability::POOL_ACQUIRE_VALID_PAIRS;

/// Raw Prometheus series ceiling per relay pod for the operation-aware contract.
pub const DB_POOL_ACQUIRE_RAW_SERIES_PER_POD: usize =
    runtime::observability::POOL_ACQUIRE_RAW_SERIES_PER_POD;

/// Valid database connection role/step pairs with a start counter.
pub const DB_CONNECTION_STARTED_STEPS: [(DbPoolRole, DbConnectionStep); 5] =
    runtime::CONNECTION_STARTED_STEPS;

/// Valid database connection role/step pairs with a duration histogram.
pub const DB_CONNECTION_DURATION_STEPS: [(DbPoolRole, DbConnectionStep); 5] =
    runtime::CONNECTION_DURATION_STEPS;

/// Valid database connection role/step/outcome terminal combinations.
pub const DB_CONNECTION_TERMINALS: [(DbPoolRole, DbConnectionStep, DbConnectionOutcome); 20] =
    runtime::CONNECTION_TERMINALS;

/// Raw Prometheus series ceiling per pod for connection-step telemetry.
pub const DB_CONNECTION_RAW_SERIES_PER_POD: usize = runtime::CONNECTION_RAW_SERIES_PER_POD;
pub(crate) use runtime::{
    begin_community_event_write_transaction,
    begin_community_event_write_transaction_with_legacy_metrics, begin_community_sweep_transaction,
    begin_community_write_transaction, insert_mentions_in_transaction, observability, route_proof,
    sweep_admitted_communities, LiveHistoryRoute, ReadSessionInner, RouteDecision, RoutePredicate,
};
pub use store::{
    activity, admin_moderation, agent_grant, allowlist, api_token, archived_identities, artifact,
    artifact_sync, audit, audit_log, backfill, channel, channel_import, channel_members, community,
    community_auth, deletion, dm, entity_deletion, event, feed, git_evidence, git_grants, git_land,
    git_receipts, git_repo, git_visibility, governance, group_discovery, leader_lock, media,
    media_backfill, membership_snapshot, moderation, moderation_home_backfill, nip_fi_binding,
    nip_fi_disconnect, operator_listener, outbox, partition, personal_read, pins, product_feedback,
    push, reaction, read_state, relay_admin_actions, relay_invite, relay_members, relay_operators,
    reminder, replaceable, scheduled_send, search, search_backfill, search_index, search_outbox,
    storage_accounting, thread, thread_window, user, user_deletion, user_deletion_fences,
    user_mentions, workflow,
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
pub use nip_fi_disconnect::{
    NipFiClaimOutcome, NipFiCommandClaim, NipFiDisconnectMode, StoredNipFiDeny,
    DEFAULT_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER,
};
pub use reaction::ReactionEventInsertOutcome;
pub use reminder::{DueReminder, DueReminderKey};
pub use search::SearchStore;
pub use search_outbox::SearchIndexerPool;
pub use store::nip_fi_virtual;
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
